use std::collections::HashSet;
use std::ops::ControlFlow;
use std::sync::Arc;
use std::time::{Duration, Instant};

use quick_xml::events::Event;
use quick_xml::Reader;

use crate::chunk::ChunkKind;
use crate::rt::{self, Shutdown};
use crate::state::AppState;

use super::backfill::{AnchorSlot, BackfillStatus, ColdStart};
use super::store::ChunkStore;
use super::volume_seq::{self, VolumeSeq, VolumeWindow};
use super::{ChunkEnvelope, ChunkSink};

pub const DEFAULT_POLL_INTERVAL: Duration = Duration::from_secs(5);

/// Empty polls, with no key ever seen for the current target volume,
/// before re-listing volume folders to check for a skipped sequence
/// number (E-observed live: 79→90, 92→165, 195→268). 12 polls × 5s poll
/// interval ≈ 60s — a normal gap between chunks within a volume is a
/// handful of empty polls; a genuinely absent directory produces an
/// unbounded run of them.
const REANCHOR_EMPTY_POLLS: u32 = 12;
/// Empty polls, after real data was seen for the current target volume,
/// before giving up on it and advancing to the next one. 60 polls × 5s ≈
/// 5 minutes — longer than the re-anchor threshold because real data
/// having arrived means this is very likely the volume's actual final
/// chunk being late or lost, not an absent directory, and a false-positive
/// here abandons in-progress data. The assembly layer's own watchdog (not
/// this poller) is what eventually marks that volume `TimedOut`; this
/// threshold only stops the poller from polling a directory forever.
const STUCK_MID_VOLUME_EMPTY_POLLS: u32 = 60;
/// Consecutive `poll_once` failures (not empty polls — actual errors: HTTP,
/// connection, XML parsing) before the published status escalates from
/// `Retrying` to `Stalled`. 5 × the 5s poll interval ≈ 25s of unbroken
/// failure — `http-ingest` already retries once at the connection layer
/// (ADR-0014), so a poller-level failure here means that retry also
/// failed; this threshold is about repeated failures over time, not a
/// single dropped connection, and does not add a second retry loop on top
/// of the client's.
const STALLED_AFTER_CONSECUTIVE_ERRORS: u32 = 5;

#[derive(Debug)]
pub enum PollError {
    Http(http_ingest::Error),
    Xml(quick_xml::Error),
}

impl std::fmt::Display for PollError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Http(e) => write!(f, "HTTP error: {e}"),
            Self::Xml(e) => write!(f, "XML parse error: {e}"),
        }
    }
}

impl std::error::Error for PollError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Http(e) => Some(e),
            Self::Xml(e) => Some(e),
        }
    }
}

/// A typed classification of what went wrong, for a status bar to key off
/// of directly rather than parsing a formatted string. Deliberately
/// coarser than `PollError`/`http_ingest::Error` — just the distinctions a
/// UI plausibly cares about ("no network" vs. "S3 returned an error status"
/// vs. "the listing response itself was malformed").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IngestErrorKind {
    /// Connect, TLS, timeout, or an unexpected connection close.
    Network,
    /// An HTTP-level error status from S3 itself.
    Http { status: u16 },
    /// The XML listing response didn't parse.
    MalformedListing,
    /// A framing violation, oversized body, or other protocol-level issue
    /// that isn't simply "no network."
    Protocol,
}

impl From<&PollError> for IngestErrorKind {
    fn from(e: &PollError) -> Self {
        match e {
            PollError::Http(http_ingest::Error::Http { status }) => Self::Http { status: *status },
            // An abort is only ever seen during shutdown, and ADR-0036 §5 keeps
            // it out of the status; named here so it never reads as a
            // protocol fault if one does surface.
            PollError::Http(
                http_ingest::Error::Connect(_)
                | http_ingest::Error::Tls(_)
                | http_ingest::Error::Timeout { .. }
                | http_ingest::Error::Closed
                | http_ingest::Error::Aborted,
            ) => Self::Network,
            PollError::Http(_) => Self::Protocol,
            PollError::Xml(_) => Self::MalformedListing,
        }
    }
}

/// The poller's current health, as an [`rt::watch`] value (stage-0-1-close-the-acquisition-path.md S1-W3b, FR-DA-5).
/// A watch rather than a queue: a status bar wants the *latest* status every
/// frame, not a queue of every transition, and a watch reader cannot apply
/// backpressure to the poller if nothing is reading it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IngestState {
    Polling,
    /// `attempts` consecutive `poll_once` failures so far, below the
    /// `Stalled` threshold.
    Retrying { attempts: u32 },
    /// `poll_once` has failed `STALLED_AFTER_CONSECUTIVE_ERRORS` times in a
    /// row.
    Stalled,
    /// `apply_recovery` (stage-0-1-close-the-acquisition-path.md S1-W3a) is re-anchoring or advancing past a
    /// stalled volume this poll.
    ReAnchoring,
}

#[derive(Debug, Clone)]
pub struct IngestStatus {
    pub state: IngestState,
    pub last_success: Option<Instant>,
    /// Typed, not a formatted string — see `IngestErrorKind`.
    pub last_error: Option<IngestErrorKind>,
    /// The last volume-sequence number whose `-E` chunk was seen (i.e. fully
    /// delivered). `None` until the first volume completes — no longer a `0`
    /// sentinel, and no longer republished as `new_target - 1` on a re-anchor
    /// (stage-6a-part-a-stale-data.md §2.3).
    pub current_volume: Option<VolumeSeq>,
    /// Launch backfill's progress (ADR-0033). Written by the backfill task,
    /// not the poller — both publish into this one watch with
    /// [`rt::Publisher::modify`], each touching only its own fields.
    pub backfill: BackfillStatus,
}

/// Writes [`IngestStatus`]. One is created up front and cloned into every
/// ingest unit and every restart of one, so `AppState`'s reader outlives them
/// all.
pub type StatusPublisher = rt::Publisher<IngestStatus>;
/// Reads [`IngestStatus`]; `AppState` holds one (FR-DA-5).
pub type StatusReader = rt::Reader<IngestStatus>;

impl Default for IngestStatus {
    fn default() -> Self {
        Self {
            state: IngestState::Polling,
            last_success: None,
            last_error: None,
            current_volume: None,
            backfill: BackfillStatus::Off,
        }
    }
}

/// The chunk bucket keys objects as `SITE/<volume-sequence>/<timestamp>-<n>-<kind>`
/// (confirmed live 2026-07-31 — see `docs/archive/plans/dependency-inventory-remediation.md`,
/// §9.1, the W1 results; corrects an earlier assumption of a `SITE/YYYY/MM/DD/HH/...` calendar
/// layout). `<volume-sequence>` is an unpadded **cyclic counter over `1..=999`**,
/// scoped to the site, incrementing once per volume scan and rolling `999 → 1`; it
/// is *not* monotonically increasing (the wrong assumption was written here first
/// and then coded to — stage-6a-part-a-stale-data.md §1, stage-6a-time-handling.md A1) and is not derivable from wall-clock
/// time. See [`super::volume_seq`]'s module doc for the measurement. Its lexical
/// order does **not** match numeric order across digit widths (`"78"` sorts after
/// `"709"`), so it cannot be used as a flat `start-after` anchor the way a
/// zero-padded or timestamp-based key could. `S3Poller` therefore tracks position
/// as a [`VolumeSeq`], discovered by listing the bucket's first-level
/// `CommonPrefixes` (`list_volume_folders`), and only uses lexical `start-after`
/// ordering *within* one volume's directory, where the fixed-width
/// `<timestamp>-<n>-<kind>` names do sort chronologically.
///
/// Each chunk goes to the [`ChunkSink`] as soon as its GET returns, and the
/// `start-after` cursor moves past a key only once that key has been fed, so
/// a failed poll resumes at the key that failed (`poll_once`).
pub struct S3Poller<S: ChunkStore = http_ingest::S3Client> {
    site_id: String,
    client: S,
    /// The volume-sequence directory currently being drained. `None` only
    /// before the first poll resolves it (cold path). Separate from
    /// `last_completed_volume` so neither has to serve double duty (stage-6a-part-a-stale-data.md §2.3).
    target: Option<VolumeSeq>,
    /// Volume-sequence number of the last volume whose `-E` chunk has been seen
    /// (i.e. fully delivered). `None` until the first volume completes; this is
    /// the honest "fully delivered" number published in `IngestStatus`.
    last_completed_volume: Option<VolumeSeq>,
    /// `start-after` key within `target`. Reset to `None` whenever that volume
    /// completes and the poller moves on to the next one.
    last_seen_key: Option<String>,
    /// Empty polls in a row for the volume currently being drained. Reset
    /// to 0 whenever a key is seen or the target volume changes.
    consecutive_empty_polls: u32,
    /// Whether any key has been seen yet for the volume currently being
    /// drained. Distinguishes "this directory doesn't exist yet" (a
    /// skipped sequence number) from "stuck partway through a real
    /// volume" (stage-0-1-close-the-acquisition-path.md S1-W3a) — both otherwise look identical (zero keys
    /// returned).
    seen_any_key_in_current_volume: bool,
    /// Consecutive `poll_once` failures. Reset to 0 on any success.
    consecutive_errors: u32,
    status: StatusPublisher,
    /// Where the cold start's listing and anchor go for launch backfill
    /// (ADR-0033). `None` when backfill is off.
    anchor_slot: Option<Arc<AnchorSlot>>,
    /// The cold start's listing and anchor, held until the poll that made
    /// them has delivered its chunks — so backfill's first request goes out
    /// only after the live volume's have (live first, ADR-0033).
    pending_cold_start: Option<ColdStart>,
}

impl<S: ChunkStore> S3Poller<S> {
    /// `status` is external, not owned/created here (stage-2-make-the-application-exist.md S2-W2) — `AppState`
    /// holds a [`StatusReader`] (FR-DA-5) that must survive across pipeline
    /// restarts, but a panicking `S3Poller` does not: the supervisor
    /// (`pipeline::supervise`) rebuilds a fresh `S3Poller` on every restart,
    /// and every one of those must publish into the *same* long-lived watch
    /// for `AppState`'s reader to keep working. [`StatusPublisher`] is
    /// cheaply `Clone`, so callers hand each new poller a clone of one
    /// publisher created once, up front.
    pub fn new(site_id: impl Into<String>, client: S, status: StatusPublisher) -> Self {
        Self {
            site_id: site_id.into(),
            client,
            target: None,
            last_completed_volume: None,
            last_seen_key: None,
            consecutive_empty_polls: 0,
            seen_any_key_in_current_volume: false,
            consecutive_errors: 0,
            status,
            anchor_slot: None,
            pending_cold_start: None,
        }
    }

    /// Hand the cold start's listing and anchor to launch backfill through
    /// `slot` (ADR-0033). The slot is shared by every poller a supervised
    /// restart builds; only the first cold start that succeeds publishes.
    pub fn with_anchor_slot(mut self, slot: Arc<AnchorSlot>) -> Self {
        self.anchor_slot = Some(slot);
        self
    }

    /// Runs the polling loop, handing each new chunk to `sink` on this
    /// thread and publishing health updates to [`StatusPublisher`]. Returns
    /// when `sink` breaks or `shutdown` is set: the sleep between polls
    /// waits on the shutdown signal itself, and a request in flight is ended
    /// by the client's abort handle, which `Pipeline::shutdown` aborts.
    /// Errors are classified and published rather than causing the loop to
    /// exit, except one seen during shutdown, which is not a fault and is not
    /// reported (ADR-0036 §5). It never stops on its own.
    ///
    /// Polls are `poll_interval` apart, start to start ([`next_poll`],
    /// ADR-0036 §9).
    pub fn run(mut self, app_state: &AppState, shutdown: &Shutdown, poll_interval: Duration, sink: &mut impl ChunkSink) {
        let mut scheduled = Instant::now();
        loop {
            if shutdown.sleep_until(scheduled).is_none() {
                return;
            }
            match self.poll_once(app_state, sink) {
                Ok(flow) => {
                    self.consecutive_errors = 0;
                    let current_volume = self.last_completed_volume;
                    self.status.modify(|s| {
                        s.state = IngestState::Polling;
                        s.last_success = Some(Instant::now());
                        s.current_volume = current_volume;
                    });
                    if flow.is_break() {
                        return;
                    }
                    if let (Some(slot), Some(cold_start)) = (&self.anchor_slot, self.pending_cold_start.take()) {
                        slot.publish(cold_start);
                    }
                }
                Err(_) if shutdown.is_set() => return,
                Err(e) => {
                    self.consecutive_errors += 1;
                    let kind = IngestErrorKind::from(&e);
                    let ingest_state = if self.consecutive_errors >= STALLED_AFTER_CONSECUTIVE_ERRORS {
                        IngestState::Stalled
                    } else {
                        IngestState::Retrying { attempts: self.consecutive_errors }
                    };
                    self.status.modify(|s| {
                        s.state = ingest_state;
                        s.last_error = Some(kind);
                    });
                    app_state.report(crate::event::Event::PollFailed(e));
                }
            }
            let now = Instant::now();
            sink.idle(now);
            scheduled = next_poll(scheduled, poll_interval, now);
        }
    }

    /// One poll: list what is new in the target volume and hand each chunk
    /// to `sink` as soon as its GET returns (ADR-0033
    /// §9.2). `Break` when the sink broke.
    fn poll_once(&mut self, app_state: &AppState, sink: &mut impl ChunkSink) -> Result<ControlFlow<()>, PollError> {
        let prefix = format!("{}/", self.site_id);

        let target = match self.target {
            Some(t) => t,
            None => {
                let folders = list_volume_folders(&mut self.client, app_state, &prefix)?;
                self.report_ambiguity(app_state, &folders);
                // Cold start: anchor to the newest retained volume (partial,
                // and therefore the lowest-latency choice) so the first
                // render is the live volume (dependency-inventory-remediation.md E-10). The poller itself never
                // walks backwards; when launch backfill is on, the volumes
                // behind this anchor are fetched by the backfill task on its
                // own connection (ADR-0033), from this same listing.
                let t = cold_start_target(&folders);
                self.target = Some(t);
                if self.anchor_slot.is_some() {
                    self.pending_cold_start = Some(ColdStart { folders, anchor: t });
                }
                t
            }
        };
        let volume_prefix = format!("{prefix}{target}/");

        let start_after = self.last_seen_key.clone();
        let (keys, _pages) = list_all_keys_after(&mut self.client, &volume_prefix, start_after.as_deref())?;

        if keys.is_empty() {
            self.consecutive_empty_polls += 1;
            self.apply_recovery(app_state, &prefix, target)?;
            return Ok(ControlFlow::Continue(()));
        }

        self.consecutive_empty_polls = 0;
        self.seen_any_key_in_current_volume = true;

        // Each chunk goes to the sink as soon as it is fetched, and
        // last_seen_key moves past a key only once that key has been fed (or,
        // for an unknown suffix, skipped). A fetch failure at key k leaves the
        // keys before k fed and the cursor past them, so the next poll resumes
        // at k: no chunk is fed twice and none is skipped, and the chunks
        // already in hand are not refetched. The `?` returns before the cursor
        // moves past k.
        for key in keys {
            let Some(envelope) = fetch_key(&mut self.client, app_state, &key)? else {
                self.last_seen_key = Some(key);
                continue;
            };
            let is_end = envelope.kind == ChunkKind::End;
            let flow = sink.chunk(envelope);
            self.last_seen_key = Some(key);
            if is_end {
                // Volume complete: move on to the next volume-sequence
                // directory next poll — `succ` rolls `999 → 1`. If that
                // directory never appears (an RDA restart skips sequence
                // numbers, as observed live) apply_recovery's re-anchor path
                // (stage-0-1-close-the-acquisition-path.md S1-W3a) is what keeps the poller from stalling on a
                // directory that will never exist. Nothing after the `-E` in
                // this listing belongs to the volume, so stop here.
                self.last_completed_volume = Some(target);
                self.target = Some(target.succ());
                self.last_seen_key = None;
                self.seen_any_key_in_current_volume = false;
                return Ok(flow);
            }
            if flow.is_break() {
                return Ok(flow);
            }
        }

        Ok(ControlFlow::Continue(()))
    }

    /// Skipped-volume and stuck-mid-volume recovery (stage-0-1-close-the-acquisition-path.md S1-W3a). Called only
    /// when `poll_once` saw zero keys this poll. Re-listing the bucket's
    /// volume folders costs a measured ~196ms (dependency-inventory-
    /// remediation.md §2.1), so this only does it when
    /// `REANCHOR_EMPTY_POLLS` have passed with no key seen at all for
    /// `target_volume` — and throttles back to checking again only every
    /// `REANCHOR_EMPTY_POLLS` polls thereafter, not on every poll.
    fn apply_recovery(
        &mut self,
        app_state: &AppState,
        prefix: &str,
        target: VolumeSeq,
    ) -> Result<(), PollError> {
        let poll_state = PollState {
            current_target: target,
            consecutive_empty_polls: self.consecutive_empty_polls,
            seen_any_key_in_current_volume: self.seen_any_key_in_current_volume,
        };

        let should_relist = !poll_state.seen_any_key_in_current_volume
            && poll_state.consecutive_empty_polls >= REANCHOR_EMPTY_POLLS;
        let listing = if should_relist {
            let folders = list_volume_folders(&mut self.client, app_state, prefix)?;
            self.report_ambiguity(app_state, &folders);
            Some(folders)
        } else {
            None
        };

        let empty_polls = poll_state.consecutive_empty_polls;
        match next_target(&poll_state, listing.as_deref()) {
            PollAction::Continue => {
                if should_relist {
                    // Checked and found no gap; wait another full
                    // REANCHOR_EMPTY_POLLS before checking again.
                    self.consecutive_empty_polls = 0;
                }
            }
            PollAction::ReAnchor { new_target } => {
                app_state.report(crate::event::Event::ReAnchored {
                    from_volume: target,
                    to_volume: new_target,
                    empty_polls,
                });
                self.begin_recovery_at(new_target);
            }
            PollAction::AdvancePastStuckVolume { new_target } => {
                app_state.report(crate::event::Event::AdvancedPastStalledVolume {
                    from_volume: target,
                    to_volume: new_target,
                    empty_polls,
                });
                self.begin_recovery_at(new_target);
            }
        }

        Ok(())
    }

    /// The field/status resets common to both recovery actions (stage-6a-part-a-stale-data.md §2.3):
    /// point `target` at `new_target`, drop the in-volume position, and
    /// publish `ReAnchoring`. Deliberately does **not** touch
    /// `last_completed_volume` or `current_volume` — a re-anchor does not
    /// deliver a volume, so the published "fully delivered" number must not
    /// move (today's code republishes `new_target - 1` for a volume that was
    /// never delivered).
    fn begin_recovery_at(&mut self, new_target: VolumeSeq) {
        self.status.modify(|s| s.state = IngestState::ReAnchoring);
        self.target = Some(new_target);
        self.last_seen_key = None;
        self.consecutive_empty_polls = 0;
        self.seen_any_key_in_current_volume = false;
    }

    /// Reports [`Event::VolumeSequenceOrderAmbiguous`] once per listing when
    /// the retained arc has no gap wide enough to trust as the retention
    /// boundary ([`volume_seq::MIN_TRUSTED_BOUNDARY_GAP`]). The pick is still
    /// deterministic; this only tells the operator the assumption behind it
    /// has weakened. Done here, not in the pure `VolumeWindow`, so the pure
    /// type does no I/O.
    fn report_ambiguity(&self, app_state: &AppState, folders: &[VolumeSeq]) {
        if let Some(window) = VolumeWindow::from_listing(folders) {
            if window.largest_gap() < volume_seq::MIN_TRUSTED_BOUNDARY_GAP {
                app_state.report(crate::event::Event::VolumeSequenceOrderAmbiguous {
                    largest_gap: window.largest_gap(),
                    folder_count: folders.len(),
                });
            }
        }
    }
}

/// Lists the numeric volume-sequence subdirectories directly under `prefix`
/// (e.g. `KDOX/166/`, `KDOX/167/`), using S3's `delimiter=/` so the response
/// is `CommonPrefixes` rather than a flat, potentially enormous object listing.
/// Free, not a method, so launch backfill (ADR-0033) shares it on its own
/// client rather than a copy of it.
pub(super) fn list_volume_folders<S: ChunkStore>(
    client: &mut S,
    app_state: &AppState,
    prefix: &str,
) -> Result<Vec<VolumeSeq>, PollError> {
    let mut folders = Vec::new();
    let mut continuation_token: Option<String> = None;

    loop {
        let body = client
            .list_prefix(prefix, None, continuation_token.as_deref(), Some("/"))
            .map_err(PollError::Http)?;

        let page = parse_list_xml(&body)?;
        for common_prefix in &page.common_prefixes {
            match parse_volume_folder(prefix, common_prefix) {
                Some(volume) => folders.push(volume),
                None => app_state
                    .report(crate::event::Event::UnrecognizedVolumeFolder { entry: common_prefix.clone() }),
            }
        }

        if !page.is_truncated {
            break;
        }
        continuation_token = page.next_token;
    }

    Ok(folders)
}

/// Lists every key under `prefix` (one volume-sequence directory) that sorts
/// after `start_after`, paging via continuation token. `None` lists the whole
/// directory. Keys inside one volume directory use a fixed-width timestamp
/// plus zero-padded sequence number, so lexical order matches chronological
/// order here — unlike the volume-sequence directory names themselves
/// (see `list_volume_folders`).
///
/// Returns the collected keys plus the number of S3 list pages fetched — the
/// page count is measurement instrumentation for the dependency-inventory-remediation.md W1 cold-start timing
/// harness (see `mod tests`), not needed by `poll_once` itself.
pub(super) fn list_all_keys_after<S: ChunkStore>(
    client: &mut S,
    prefix: &str,
    start_after: Option<&str>,
) -> Result<(Vec<String>, usize), PollError> {
    let mut all_keys = Vec::new();
    let mut continuation_token: Option<String> = None;
    let mut first_page = true;
    let mut pages = 0usize;

    loop {
        // start-after is only valid on the first page; continuation-token
        // encodes position implicitly on subsequent pages and must not
        // be combined with it.
        let body = client
            .list_prefix(
                prefix,
                if first_page { start_after } else { None },
                continuation_token.as_deref(),
                None,
            )
            .map_err(PollError::Http)?;
        pages += 1;

        let page = parse_list_xml(&body)?;
        all_keys.extend(page.keys);

        if !page.is_truncated {
            break;
        }
        continuation_token = page.next_token;
        first_page = false;
    }

    Ok((all_keys, pages))
}

/// Fetches one key. `Ok(None)` for a key whose suffix is not a known chunk
/// kind: reported once as `UnrecognizedKeySuffix` and not fetched. Whether
/// the chunk was an `-E` is the caller's to read from `envelope.kind`. The
/// one-key fetch shared by the live poller and launch backfill (ADR-0033).
pub(super) fn fetch_key<S: ChunkStore>(
    client: &mut S,
    app_state: &AppState,
    key: &str,
) -> Result<Option<ChunkEnvelope>, PollError> {
    let Some(kind) = chunk_kind_from_key(key) else {
        app_state.report(crate::event::Event::UnrecognizedKeySuffix { key: key.to_owned() });
        return Ok(None);
    };
    let raw_bytes = client.get_object(key).map_err(PollError::Http)?;
    Ok(Some(ChunkEnvelope { kind, raw_bytes }))
}

/// When the poll after one scheduled for `scheduled` starts (ADR-0036 §9):
/// `poll_interval` after it, start to start, or `now` if that has already
/// passed. A poll that overran its slot, or a stall, is followed by one poll
/// at once and then the cadence resumes from there: missed polls are never
/// made up in a burst, since each poll fetches everything new anyway.
fn next_poll(scheduled: Instant, poll_interval: Duration, now: Instant) -> Instant {
    (scheduled + poll_interval).max(now)
}

/// The volume directory a cold start should begin draining: the newest
/// retained volume (partial, and therefore the lowest-latency choice — see
/// plan §2.4), or [`VolumeSeq::MIN`] when the site has no data at all. "Newest"
/// is [`VolumeWindow`]'s wrap-aware pick, which degenerates to the numeric max
/// for an unwrapped listing — so the pre-wrap behaviour is preserved verbatim.
/// Pure function, testable offline.
fn cold_start_target(folders: &[VolumeSeq]) -> VolumeSeq {
    VolumeWindow::from_listing(folders).map_or(VolumeSeq::MIN, |w| w.newest())
}

/// The volumes launch backfill fetches (ADR-0033): up to `n` listed volumes
/// behind `anchor`, **newest first**, walking back through the retained arc
/// with [`VolumeSeq::pred`] — wrap-aware, so `1 → 999` is a step, not a
/// jump — and stopping at the arc's oldest end. A sequence number missing
/// from `folders` (an RDA restart skips some) is passed over, not fetched;
/// `n` larger than the listing returns everything behind the anchor. Pure,
/// like [`cold_start_target`], whose `folders` it is given.
pub(crate) fn backfill_targets(folders: &[VolumeSeq], anchor: VolumeSeq, n: usize) -> Vec<VolumeSeq> {
    let Some(window) = VolumeWindow::from_listing(folders) else {
        return Vec::new();
    };
    let listed: HashSet<VolumeSeq> = folders.iter().copied().collect();
    let mut targets = Vec::new();
    let mut v = anchor;
    for _ in 0..window.position(anchor) {
        if targets.len() == n {
            break;
        }
        v = v.pred();
        if listed.contains(&v) {
            targets.push(v);
        }
    }
    targets
}

/// Minimal state `next_target` needs to decide what to do about an empty
/// poll. Deliberately narrower than all of `S3Poller` — same spirit as
/// `cold_start_target` being a pure, offline-testable function.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PollState {
    /// The volume-sequence directory `poll_once` was draining this cycle.
    current_target: VolumeSeq,
    consecutive_empty_polls: u32,
    seen_any_key_in_current_volume: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PollAction {
    /// Keep polling `current_target`; nothing has crossed a threshold.
    Continue,
    /// A gap was found: `current_target` will never produce data because a
    /// later volume already exists. Anchor to `new_target` instead.
    ReAnchor { new_target: VolumeSeq },
    /// `current_target` produced real data but has now stalled past the
    /// longer threshold. Give up on it and move to `new_target`.
    AdvancePastStuckVolume { new_target: VolumeSeq },
}

/// Pure decision function for stage-0-1-close-the-acquisition-path.md S1-W3a's skipped-volume and
/// stuck-mid-volume recovery. `listing` is the volume-sequence folders from a
/// fresh `list_volume_folders` call — `Some` only when the
/// caller actually performed that (costly) listing this poll, which itself
/// only happens when `state` already indicates a re-anchor check is due
/// (see `S3Poller::apply_recovery`). Passing `None` when nothing was
/// fetched avoids pretending a decision was made from data that was never
/// gathered.
fn next_target(state: &PollState, listing: Option<&[VolumeSeq]>) -> PollAction {
    if !state.seen_any_key_in_current_volume && state.consecutive_empty_polls >= REANCHOR_EMPTY_POLLS {
        if let Some(folders) = listing {
            if let Some(window) = VolumeWindow::from_listing(folders) {
                // Recovery lands on a *complete* volume, one behind the newest
                // — unlike the cold start, which takes the partial newest for
                // latency (stage-6a-part-a-stale-data.md §2.4). Never re-anchor backwards *in time*:
                // across a wrap the correct move is backwards numerically,
                // which is why this compares positions in the retained arc,
                // not integers.
                let candidate = window.newest().pred();
                if window.is_after(candidate, state.current_target) {
                    return PollAction::ReAnchor { new_target: candidate };
                }
            }
        }
        return PollAction::Continue;
    }

    if state.seen_any_key_in_current_volume && state.consecutive_empty_polls >= STUCK_MID_VOLUME_EMPTY_POLLS {
        return PollAction::AdvancePastStuckVolume { new_target: state.current_target.succ() };
    }

    PollAction::Continue
}

/// Parses the numeric volume-sequence directory name out of a `CommonPrefixes`
/// entry like `KDOX/166/`, given the enclosing `KDOX/` prefix. `None` for
/// anything that isn't a plain unsigned integer directory — defensive, since
/// the bucket's exact layout is observed behavior, not a documented contract.
fn parse_volume_folder(prefix: &str, common_prefix: &str) -> Option<VolumeSeq> {
    let n: u64 = common_prefix.strip_prefix(prefix)?.strip_suffix('/')?.parse().ok()?;
    VolumeSeq::new(n)
}

/// Which of the tags we care about the reader is currently inside. Tracked as
/// an enum rather than an owned tag-name `String` so that ignored tags (the
/// vast majority in a listing response) cost neither an allocation nor a copy.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ListTag {
    Key,
    IsTruncated,
    NextContinuationToken,
    /// A `<Prefix>` nested inside `<CommonPrefixes>`. Distinct from the
    /// top-level `<Prefix>` (which just echoes the request's `prefix` query
    /// param and must not be captured) — see `in_common_prefixes` below.
    CommonPrefix,
    Other,
}

struct ListPage {
    keys: Vec<String>,
    common_prefixes: Vec<String>,
    is_truncated: bool,
    next_token: Option<String>,
}

/// Resolves a `quick-xml` 0.41+ `Event::GeneralRef` (`&entity;`) to its character.
/// Numeric references (`&#38;`, `&#x26;`) are handled by `BytesRef::resolve_char_ref`;
/// XML defines exactly five built-in named entities (there is no DTD here to define
/// more), so anything else is a genuine, rejected framing violation rather than
/// something to guess at.
fn resolve_general_ref(bytes_ref: &quick_xml::events::BytesRef) -> Result<char, quick_xml::Error> {
    if let Some(ch) = bytes_ref.resolve_char_ref()? {
        return Ok(ch);
    }
    match bytes_ref.decode()?.as_ref() {
        "amp" => Ok('&'),
        "lt" => Ok('<'),
        "gt" => Ok('>'),
        "apos" => Ok('\''),
        "quot" => Ok('"'),
        other => Err(quick_xml::escape::EscapeError::UnrecognizedEntity(0..0, other.to_string()).into()),
    }
}

fn parse_list_xml(body: &[u8]) -> Result<ListPage, PollError> {
    let mut reader = Reader::from_reader(body);
    reader.config_mut().trim_text(true);

    let mut buf = Vec::new();
    let mut keys: Vec<String> = Vec::new();
    let mut common_prefixes: Vec<String> = Vec::new();
    let mut is_truncated = false;
    let mut next_token: Option<String> = None;
    let mut in_tag = ListTag::Other;
    let mut in_common_prefixes = false;
    // Accumulates one element's text across possibly several Text/GeneralRef
    // events — quick-xml 0.41 emits entity references (`&amp;` etc.) as
    // separate GeneralRef events rather than pre-expanding them inline, so a
    // single element's content can no longer be assumed to arrive as one
    // Text event.
    let mut current_text = String::new();

    loop {
        buf.clear();
        match reader.read_event_into(&mut buf).map_err(PollError::Xml)? {
            Event::Start(e) => {
                current_text.clear();
                in_tag = match e.name().as_ref() {
                    b"CommonPrefixes" => {
                        in_common_prefixes = true;
                        ListTag::Other
                    }
                    b"Key" => ListTag::Key,
                    b"IsTruncated" => ListTag::IsTruncated,
                    b"NextContinuationToken" => ListTag::NextContinuationToken,
                    b"Prefix" if in_common_prefixes => ListTag::CommonPrefix,
                    _ => ListTag::Other,
                };
            }
            // Only the tags above ever need the text node materialized; every
            // other tag's text (Name, Size, LastModified, ...) is skipped
            // without allocating.
            Event::Text(e) if in_tag != ListTag::Other => {
                current_text.push_str(&e.decode().map_err(|err| PollError::Xml(err.into()))?);
            }
            Event::GeneralRef(e) if in_tag != ListTag::Other => {
                current_text.push(resolve_general_ref(&e).map_err(PollError::Xml)?);
            }
            Event::End(e) => {
                match in_tag {
                    ListTag::Key => keys.push(std::mem::take(&mut current_text)),
                    ListTag::CommonPrefix => common_prefixes.push(std::mem::take(&mut current_text)),
                    ListTag::IsTruncated => is_truncated = current_text == "true",
                    ListTag::NextContinuationToken => {
                        next_token = Some(std::mem::take(&mut current_text))
                    }
                    ListTag::Other => {}
                }
                if e.name().as_ref() == b"CommonPrefixes" {
                    in_common_prefixes = false;
                }
                in_tag = ListTag::Other;
            }
            Event::Eof => break,
            _ => {}
        }
    }

    Ok(ListPage { keys, common_prefixes, is_truncated, next_token })
}

fn chunk_kind_from_key(key: &str) -> Option<ChunkKind> {
    match key.as_bytes().last()? {
        b'S' => Some(ChunkKind::Start),
        b'I' => Some(ChunkKind::Intermediate),
        b'E' => Some(ChunkKind::End),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;

    use crate::state::RetentionPolicy;
    use crate::test_support::app_state_with;

    #[test]
    fn chunk_kind_from_known_suffixes() {
        assert_eq!(chunk_kind_from_key("KDOX/166/20260728-095259-001-S"), Some(ChunkKind::Start));
        assert_eq!(chunk_kind_from_key("KDOX/166/20260728-095259-002-I"), Some(ChunkKind::Intermediate));
        assert_eq!(chunk_kind_from_key("KDOX/166/20260728-095259-079-E"), Some(ChunkKind::End));
        assert_eq!(chunk_kind_from_key("KDOX/166/20260728-095259-079-X"), None);
        assert_eq!(chunk_kind_from_key(""), None);
    }

    fn seq(n: u64) -> VolumeSeq {
        VolumeSeq::new(n).unwrap()
    }

    /// The 2026-09-04T00:55Z KDOX listing (volume_seq's module doc), rebuilt
    /// from its three contiguous runs so this fixture is the measurement.
    fn measured_kdox_wrap() -> Vec<VolumeSeq> {
        (1..=199).chain(std::iter::once(659)).chain(749..=999).map(seq).collect()
    }

    #[test]
    fn cold_start_target_of_an_empty_listing_is_the_first_sequence_number() {
        assert_eq!(cold_start_target(&[]), VolumeSeq::MIN);
    }

    #[test]
    fn cold_start_target_is_the_newest_retained_volume() {
        assert_eq!(cold_start_target(&[seq(5)]), seq(5));
        assert_eq!(cold_start_target(&[seq(3), seq(9), seq(7)]), seq(9));
        // Unpadded lexical order would sort "9" after "78"/"79"; the pick is
        // numeric, not from listing order.
        assert_eq!(cold_start_target(&[seq(9), seq(78), seq(79)]), seq(79));
    }

    #[test]
    fn cold_start_target_of_a_single_volume_one_folder_is_volume_one() {
        assert_eq!(cold_start_target(&[seq(1)]), VolumeSeq::MIN);
    }

    #[test]
    fn cold_start_target_across_the_measured_wrap_is_the_live_volume() {
        // stage-6a-time-handling.md §1.2 verbatim: a numeric max would return 999 (03:08Z data);
        // the wrap-aware pick returns 199, the live volume seconds old.
        assert_eq!(cold_start_target(&measured_kdox_wrap()), seq(199));
    }

    #[test]
    fn backfill_targets_of_an_empty_listing_is_empty() {
        assert!(backfill_targets(&[], VolumeSeq::MIN, 11).is_empty());
    }

    #[test]
    fn backfill_targets_walk_back_from_the_anchor_newest_first() {
        let folders: Vec<VolumeSeq> = (100..=120).map(seq).collect();
        assert_eq!(backfill_targets(&folders, seq(120), 3), vec![seq(119), seq(118), seq(117)]);
        assert!(backfill_targets(&folders, seq(120), 0).is_empty());
    }

    #[test]
    fn backfill_targets_skip_sequence_numbers_missing_from_the_listing() {
        // 92→165 is the largest observed skip; 116 and 117 are simply absent.
        let folders: Vec<VolumeSeq> = [110, 111, 112, 113, 114, 115, 118, 119, 120].into_iter().map(seq).collect();
        assert_eq!(backfill_targets(&folders, seq(120), 4), vec![seq(119), seq(118), seq(115), seq(114)]);
    }

    #[test]
    fn backfill_targets_stop_at_the_oldest_retained_volume_when_n_exceeds_the_listing() {
        let folders: Vec<VolumeSeq> = (5..=9).map(seq).collect();
        assert_eq!(backfill_targets(&folders, seq(9), 100), vec![seq(8), seq(7), seq(6), seq(5)]);
        assert!(backfill_targets(&[seq(9)], seq(9), 100).is_empty(), "nothing behind a lone anchor");
    }

    #[test]
    fn backfill_targets_cross_the_measured_wrap() {
        let folders = measured_kdox_wrap();
        let anchor = cold_start_target(&folders);
        assert_eq!(anchor, seq(199));
        let eleven = backfill_targets(&folders, anchor, 11);
        assert_eq!(eleven, (188..=198).rev().map(seq).collect::<Vec<_>>());

        // Everything behind the live volume: 198..1, then across the wrap to
        // 999..749, then the lone 659 — and never 999's "numerically larger"
        // neighbours ahead of 1.
        let all = backfill_targets(&folders, anchor, usize::MAX);
        assert_eq!(all.len(), folders.len() - 1);
        assert_eq!(all[197], seq(1));
        assert_eq!(all[198], seq(999), "1 → 999 is one step back, not a jump");
        assert_eq!(all.last(), Some(&seq(659)), "the oldest retained volume is last");
    }

    #[test]
    fn the_volume_after_the_last_sequence_number_is_the_first() {
        // The poller's advance site (`saw_end` in `poll_once`): stage-6a-time-handling.md §1.3's
        // `1000` target can no longer be formed.
        assert_eq!(VolumeSeq::MAX.succ(), VolumeSeq::MIN);
    }

    fn poll_state(current_target: u64, consecutive_empty_polls: u32, seen_any_key: bool) -> PollState {
        PollState {
            current_target: seq(current_target),
            consecutive_empty_polls,
            seen_any_key_in_current_volume: seen_any_key,
        }
    }

    #[test]
    fn normal_empty_polls_below_threshold_do_not_reanchor() {
        let state = poll_state(90, REANCHOR_EMPTY_POLLS - 1, false);
        assert_eq!(next_target(&state, None), PollAction::Continue);
        // Even if a listing happened to be available, still below
        // threshold means it must not be used.
        assert_eq!(next_target(&state, Some(&[seq(90)])), PollAction::Continue);
    }

    #[test]
    fn gap_in_listing_reanchors_forward() {
        // Volume 90 never materializes; 92 through 165 do (E-observed gap).
        let state = poll_state(90, REANCHOR_EMPTY_POLLS, false);
        let folders: Vec<VolumeSeq> = (92..=165).map(seq).collect();
        assert_eq!(
            next_target(&state, Some(&folders)),
            PollAction::ReAnchor { new_target: seq(164) }
        );
    }

    #[test]
    fn no_gap_in_listing_does_not_reanchor() {
        // The directory just hasn't appeared yet — normal cold-tail wait.
        let state = poll_state(90, REANCHOR_EMPTY_POLLS, false);
        assert_eq!(next_target(&state, Some(&[seq(89)])), PollAction::Continue);
    }

    #[test]
    fn reanchor_never_moves_backwards_past_current_target() {
        // A stale/short listing must never suggest going backwards.
        let state = poll_state(200, REANCHOR_EMPTY_POLLS, false);
        assert_eq!(next_target(&state, Some(&[seq(5), seq(10), seq(50)])), PollAction::Continue);
    }

    #[test]
    fn reanchor_does_not_move_backwards_in_time_across_a_wrap() {
        // Just after a wrap: current_target is 5, but the listing still holds
        // the pre-wrap tail. The pre-wrap folders are numerically larger but
        // older in time, so the re-anchor must not chase them backwards.
        let state = poll_state(5, REANCHOR_EMPTY_POLLS, false);
        let folders: Vec<VolumeSeq> = (1..=5).chain(700..=999).map(seq).collect();
        assert_eq!(next_target(&state, Some(&folders)), PollAction::Continue);
    }

    #[test]
    fn reanchor_crosses_the_wrap_to_the_live_volume() {
        // The failure mode that had no recovery path at all (stage-6a-time-handling.md §1.3):
        // stuck at 998, but the live volume is 199 (post-wrap). The correct
        // move is numerically backwards, forwards in time — to newest.pred().
        let state = poll_state(998, REANCHOR_EMPTY_POLLS, false);
        assert_eq!(
            next_target(&state, Some(&measured_kdox_wrap())),
            PollAction::ReAnchor { new_target: seq(198) }
        );
    }

    #[test]
    fn stuck_mid_volume_advances_only_after_the_longer_threshold() {
        let state = poll_state(90, STUCK_MID_VOLUME_EMPTY_POLLS - 1, true);
        assert_eq!(next_target(&state, None), PollAction::Continue);

        let state = poll_state(90, STUCK_MID_VOLUME_EMPTY_POLLS, true);
        assert_eq!(next_target(&state, None), PollAction::AdvancePastStuckVolume { new_target: seq(91) });
    }

    #[test]
    fn advance_past_stuck_volume_wraps_at_the_end_of_the_cycle() {
        let state = poll_state(999, STUCK_MID_VOLUME_EMPTY_POLLS, true);
        assert_eq!(
            next_target(&state, None),
            PollAction::AdvancePastStuckVolume { new_target: VolumeSeq::MIN }
        );
    }

    #[test]
    fn stuck_mid_volume_does_not_trigger_the_reanchor_path() {
        // seen_any_key_in_current_volume=true means this is the
        // stuck-mid-volume case, not the never-saw-a-key case, even past
        // the (smaller) reanchor threshold.
        let state = poll_state(90, REANCHOR_EMPTY_POLLS, true);
        assert_eq!(next_target(&state, Some(&[seq(92), seq(93)])), PollAction::Continue);
    }

    #[test]
    fn parse_volume_folder_accepts_plain_integer_directories() {
        assert_eq!(parse_volume_folder("KDOX/", "KDOX/166/"), Some(seq(166)));
        assert_eq!(parse_volume_folder("KDOX/", "KDOX/1/"), Some(seq(1)));
    }

    #[test]
    fn parse_volume_folder_rejects_non_numeric_or_malformed_entries() {
        assert_eq!(parse_volume_folder("KDOX/", "KDOX/166"), None); // no trailing slash
        assert_eq!(parse_volume_folder("KDOX/", "KDOX/abc/"), None); // not an integer
        assert_eq!(parse_volume_folder("KDOX/", "OTHER/166/"), None); // wrong prefix
        assert_eq!(parse_volume_folder("KDOX/", "KDOX/1000/"), None); // outside the 1..=999 cycle
    }

    #[test]
    fn ingest_error_kind_classifies_network_failures() {
        assert_eq!(
            IngestErrorKind::from(&PollError::Http(http_ingest::Error::Connect(
                std::io::Error::other("refused")
            ))),
            IngestErrorKind::Network
        );
        assert_eq!(
            IngestErrorKind::from(&PollError::Http(http_ingest::Error::Timeout {
                phase: http_ingest::Phase::Connect
            })),
            IngestErrorKind::Network
        );
        assert_eq!(IngestErrorKind::from(&PollError::Http(http_ingest::Error::Closed)), IngestErrorKind::Network);
    }

    #[test]
    fn ingest_error_kind_classifies_http_status_and_malformed_listing() {
        assert_eq!(
            IngestErrorKind::from(&PollError::Http(http_ingest::Error::Http { status: 503 })),
            IngestErrorKind::Http { status: 503 }
        );

        let xml = br#"<?xml version="1.0" encoding="UTF-8"?>
<ListBucketResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/">
  <Contents>
    <Key>KDOX/166/a&nbsp;b</Key>
  </Contents>
</ListBucketResult>"#;
        let err = match parse_list_xml(xml) {
            Err(e) => e,
            Ok(_) => panic!("unrecognized entity should fail to parse"),
        };
        assert_eq!(IngestErrorKind::from(&err), IngestErrorKind::MalformedListing);
    }

    #[test]
    fn new_poller_publishes_default_polling_status() {
        let client = http_ingest::S3Client::new(http_ingest::Bucket::Chunks);
        let (state, status) = app_state_with(RetentionPolicy::default());
        let _poller = S3Poller::new("KDOX", client, status);
        let status = state.snapshot().ingest;
        assert_eq!(status.state, IngestState::Polling);
        assert!(status.last_success.is_none());
        assert!(status.last_error.is_none());
    }

    #[test]
    fn parse_list_xml_extracts_keys() {
        let xml = br#"<?xml version="1.0" encoding="UTF-8"?>
<ListBucketResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/">
  <Name>unidata-nexrad-level2-chunks</Name>
  <Prefix>KDOX/166/</Prefix>
  <KeyCount>2</KeyCount>
  <MaxKeys>1000</MaxKeys>
  <IsTruncated>false</IsTruncated>
  <Contents>
    <Key>KDOX/166/20260728-095259-001-S</Key>
    <Size>12345</Size>
  </Contents>
  <Contents>
    <Key>KDOX/166/20260728-095259-002-I</Key>
    <Size>98765</Size>
  </Contents>
</ListBucketResult>"#;

        let page = parse_list_xml(xml).unwrap();
        assert_eq!(page.keys, vec![
            "KDOX/166/20260728-095259-001-S",
            "KDOX/166/20260728-095259-002-I",
        ]);
        assert!(page.common_prefixes.is_empty());
        assert!(!page.is_truncated);
        assert!(page.next_token.is_none());
    }

    #[test]
    fn parse_list_xml_handles_truncated() {
        let xml = br#"<?xml version="1.0" encoding="UTF-8"?>
<ListBucketResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/">
  <IsTruncated>true</IsTruncated>
  <NextContinuationToken>abc123==</NextContinuationToken>
  <Contents>
    <Key>KDOX/166/20260728-095259-001-S</Key>
    <Size>1</Size>
  </Contents>
</ListBucketResult>"#;

        let page = parse_list_xml(xml).unwrap();
        assert_eq!(page.keys.len(), 1);
        assert!(page.is_truncated);
        assert_eq!(page.next_token.as_deref(), Some("abc123=="));
    }

    #[test]
    fn parse_list_xml_extracts_common_prefixes_but_not_the_top_level_echo() {
        // The top-level <Prefix> just echoes the request's `prefix` query
        // param and must never be treated as a volume folder — only
        // <Prefix> tags nested inside <CommonPrefixes> are real folders.
        let xml = br#"<?xml version="1.0" encoding="UTF-8"?>
<ListBucketResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/">
  <Name>unidata-nexrad-level2-chunks</Name>
  <Prefix>KDOX/</Prefix>
  <Delimiter>/</Delimiter>
  <IsTruncated>false</IsTruncated>
  <CommonPrefixes>
    <Prefix>KDOX/165/</Prefix>
  </CommonPrefixes>
  <CommonPrefixes>
    <Prefix>KDOX/166/</Prefix>
  </CommonPrefixes>
</ListBucketResult>"#;

        let page = parse_list_xml(xml).unwrap();
        assert!(page.keys.is_empty());
        assert_eq!(page.common_prefixes, vec!["KDOX/165/", "KDOX/166/"]);
    }

    #[test]
    fn parse_list_xml_resolves_entity_references_split_across_events() {
        // quick-xml 0.41 emits `&amp;`, `&#38;` etc. as separate GeneralRef
        // events rather than pre-expanding them inline within Text — a key
        // containing one of these arrives as multiple events that must be
        // reassembled, not just the first Text event's content.
        let xml = br#"<?xml version="1.0" encoding="UTF-8"?>
<ListBucketResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/">
  <Contents>
    <Key>KDOX/166/a&amp;b&#38;c&#x26;d</Key>
    <Size>1</Size>
  </Contents>
</ListBucketResult>"#;

        let page = parse_list_xml(xml).unwrap();
        assert_eq!(page.keys, vec!["KDOX/166/a&b&c&d"]);
    }

    #[test]
    fn parse_list_xml_rejects_unrecognized_entity() {
        let xml = br#"<?xml version="1.0" encoding="UTF-8"?>
<ListBucketResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/">
  <Contents>
    <Key>KDOX/166/a&nbsp;b</Key>
  </Contents>
</ListBucketResult>"#;

        assert!(parse_list_xml(xml).is_err());
    }

    // --- offline driver tests (ADR-0036 §10) ---
    //
    // `poll_once` against a `FakeBucket`, and `run` through the shared
    // `Driver` harness, which runs it on a thread as `Pipeline` does.

    use crate::ingest::fake_store::{chunk_key, Driver, FakeBucket};

    const SITE: &str = "KDOX";

    fn key(seq: u64, n: usize, kind: char) -> String {
        chunk_key(SITE, seq, n, kind)
    }

    fn fake_poller(bucket: &FakeBucket) -> (S3Poller<FakeBucket>, Arc<AppState>) {
        let (state, status) = app_state_with(RetentionPolicy::default());
        (S3Poller::new(SITE, bucket.clone(), status), state)
    }

    /// One `poll_once` into a collecting sink, which never breaks.
    fn poll_into<S: ChunkStore>(
        poller: &mut S3Poller<S>,
        state: &AppState,
        chunks: &mut Vec<ChunkEnvelope>,
    ) -> Result<(), PollError> {
        let flow = poller.poll_once(state, chunks)?;
        assert!(flow.is_continue(), "a Vec sink never breaks");
        Ok(())
    }

    /// The chunks' bodies (keys, for [`FakeBucket::put_volume`] chunks).
    fn bodies(envelopes: &[ChunkEnvelope]) -> Vec<String> {
        envelopes.iter().map(|e| String::from_utf8(e.raw_bytes.to_vec()).unwrap()).collect()
    }

    /// One `poll_once`, to completion; the delivered chunks' bodies (keys).
    fn try_poll(poller: &mut S3Poller<FakeBucket>, state: &AppState) -> Result<Vec<String>, PollError> {
        let mut envelopes = Vec::new();
        poll_into(poller, state, &mut envelopes)?;
        Ok(bodies(&envelopes))
    }

    fn poll(poller: &mut S3Poller<FakeBucket>, state: &AppState) -> Vec<String> {
        try_poll(poller, state).expect("poll_once succeeds")
    }

    fn reported(state: &AppState, text: &str) -> bool {
        state.recent_events(64).iter().any(|(_, e)| e.contains(text))
    }

    /// `S3Poller::run` over `bucket`, with the anchor slot when given.
    fn run_poller(
        bucket: &FakeBucket,
        poll_interval: Duration,
        capacity: usize,
        anchor: Option<Arc<AnchorSlot>>,
    ) -> (Driver<()>, Arc<AppState>) {
        let (state, status) = app_state_with(RetentionPolicy::default());
        let (bucket, run_state) = (bucket.clone(), Arc::clone(&state));
        let driver = Driver::start(capacity, move |mut tx, shutdown, abort| {
            let mut poller = S3Poller::new(SITE, bucket.with_abort(abort), status);
            if let Some(slot) = anchor {
                poller = poller.with_anchor_slot(slot);
            }
            poller.run(&run_state, &shutdown, poll_interval, &mut tx);
        });
        (driver, state)
    }

    #[test]
    fn the_next_poll_is_one_interval_after_the_last_start_and_never_a_burst() {
        let t0 = Instant::now();
        let interval = Duration::from_secs(5);
        assert_eq!(next_poll(t0, interval, t0 + Duration::from_millis(200)), t0 + interval, "on schedule");
        let late = t0 + Duration::from_secs(20);
        assert_eq!(next_poll(t0, interval, late), late, "after a stall: once, at once");
        assert_eq!(next_poll(late, interval, late + Duration::from_millis(100)), late + interval, "then the cadence resumes");
    }

    #[test]
    fn cold_start_anchors_on_the_newest_folder_and_not_on_999_across_a_wrap() {
        let bucket = FakeBucket::default();
        for n in [5, 7, 6] {
            bucket.put_volume(SITE, n, "S");
        }
        let (mut poller, state) = fake_poller(&bucket);
        assert_eq!(poll(&mut poller, &state), vec![key(7, 1, 'S')]);
        assert_eq!(poller.target, Some(seq(7)));

        let bucket = FakeBucket::default();
        for n in (1..=40).chain(900..=999) {
            bucket.put_volume(SITE, n, "S");
        }
        bucket.set_page_size(25); // the folder listing spans six pages
        let (mut poller, state) = fake_poller(&bucket);
        assert_eq!(poll(&mut poller, &state), vec![key(40, 1, 'S')]);
        assert_eq!(poller.target, Some(seq(40)), "the live volume is 40, not the numerically larger 999");
    }

    #[test]
    fn the_cold_start_is_handed_to_backfill_only_after_its_chunks_are_delivered() {
        let bucket = FakeBucket::default();
        bucket.put_volume(SITE, 8, "S");
        let keys = bucket.put_volume(SITE, 9, "SII");
        let (slot, anchor) = AnchorSlot::new();
        // Capacity 1: the poller feeds the first chunk into the free slot,
        // fetches the second and blocks feeding it until the test takes the
        // first.
        let (mut driver, _state) = run_poller(&bucket, Duration::from_millis(10), 1, Some(slot));
        driver.wait_until("blocked feeding the second chunk", || bucket.gets().len() == 2);
        assert!(anchor.try_get().is_none(), "published before the live volume's chunks were delivered");

        assert_eq!(driver.take(keys.len()), keys);
        driver.wait_until("the cold start published", || anchor.try_get().is_some());
        let cold_start = anchor.try_get().unwrap();
        assert_eq!((cold_start.anchor, cold_start.folders), (seq(9), vec![seq(8), seq(9)]));
        driver.stop();
    }

    #[test]
    fn an_end_chunk_advances_to_the_next_volume_across_999_and_sets_the_current_volume() {
        let bucket = FakeBucket::default();
        let keys = bucket.put_volume(SITE, 999, "SIE");
        let (mut driver, state) = run_poller(&bucket, Duration::from_millis(10), 32, None);
        assert_eq!(driver.take(3), keys);
        driver.wait_until("current_volume = 999", || state.snapshot().ingest.current_volume == Some(seq(999)));

        bucket.put_volume(SITE, 1, "S");
        assert_eq!(driver.next(), key(1, 1, 'S'), "999 → 1");
        driver.stop();
    }

    #[test]
    fn a_fetch_failure_mid_poll_resumes_at_the_failed_key() {
        let bucket = FakeBucket::default();
        let keys = bucket.put_volume(SITE, 5, "SII");
        bucket.fail_get(&keys[1]);
        let (mut poller, state) = fake_poller(&bucket);

        let mut delivered = Vec::new();
        assert!(poll_into(&mut poller, &state, &mut delivered).is_err());
        assert_eq!(bodies(&delivered), vec![keys[0].clone()], "the chunk before the failure was delivered");
        assert_eq!(poll(&mut poller, &state), vec![keys[1].clone(), keys[2].clone()], "no key skipped");
        assert!(poll(&mut poller, &state).is_empty(), "none delivered twice");
        assert_eq!(bucket.gets(), vec![keys[0].clone(), keys[1].clone(), keys[1].clone(), keys[2].clone()]);
    }

    #[test]
    fn a_chunk_reaches_the_sink_before_the_next_key_is_fetched() {
        /// Records, as each chunk arrives, how many GETs the bucket has seen.
        struct Recording {
            bucket: FakeBucket,
            gets_at_chunk: Vec<usize>,
        }
        impl ChunkSink for Recording {
            fn chunk(&mut self, _envelope: ChunkEnvelope) -> ControlFlow<()> {
                self.gets_at_chunk.push(self.bucket.gets().len());
                ControlFlow::Continue(())
            }
            fn idle(&mut self, _now: Instant) {}
        }

        let bucket = FakeBucket::default();
        let keys = bucket.put_volume(SITE, 5, "SIII");
        let (mut poller, state) = fake_poller(&bucket);
        let mut sink = Recording { bucket: bucket.clone(), gets_at_chunk: Vec::new() };
        assert!(poller.poll_once(&state, &mut sink).expect("poll_once succeeds").is_continue());
        let expected: Vec<usize> = (1..=keys.len()).collect();
        assert_eq!(sink.gets_at_chunk, expected, "chunk i arrives when exactly i + 1 GETs have gone out");
    }

    #[test]
    fn a_sink_break_mid_poll_stops_run_without_fetching_further() {
        /// Breaks on the second chunk.
        struct BreakOnSecond(usize);
        impl ChunkSink for BreakOnSecond {
            fn chunk(&mut self, _envelope: ChunkEnvelope) -> ControlFlow<()> {
                self.0 += 1;
                if self.0 == 2 { ControlFlow::Break(()) } else { ControlFlow::Continue(()) }
            }
            fn idle(&mut self, _now: Instant) {}
        }

        let bucket = FakeBucket::default();
        let keys = bucket.put_volume(SITE, 5, "SII");
        let (state, status) = app_state_with(RetentionPolicy::default());
        let run_bucket = bucket.clone();
        let driver = Driver::start(1, move |_tx, shutdown, abort| {
            let poller = S3Poller::new(SITE, run_bucket.with_abort(abort), status);
            poller.run(&state, &shutdown, Duration::from_millis(10), &mut BreakOnSecond(0));
        });
        driver.join();
        assert_eq!(bucket.gets(), keys[..2].to_vec(), "the third key is never fetched");
    }

    #[test]
    fn a_key_with_an_unknown_suffix_is_reported_and_skipped() {
        let bucket = FakeBucket::default();
        let keys = bucket.put_volume(SITE, 5, "SXI");
        let (mut poller, state) = fake_poller(&bucket);
        assert_eq!(poll(&mut poller, &state), vec![keys[0].clone(), keys[2].clone()]);
        assert!(!bucket.gets().contains(&keys[1]), "never fetched");
        assert!(reported(&state, &format!("unrecognized key suffix, skipping: {}", keys[1])));
    }

    #[test]
    fn an_absent_target_with_a_later_folder_listed_re_anchors_after_the_threshold() {
        let bucket = FakeBucket::default();
        bucket.put_volume(SITE, 10, "SIE");
        let (mut poller, state) = fake_poller(&bucket);
        assert_eq!(poll(&mut poller, &state).len(), 3);
        assert_eq!(poller.target, Some(seq(11)));

        // 11 never appears; 12 and 13 do.
        bucket.put_volume(SITE, 12, "S");
        bucket.put_volume(SITE, 13, "S");
        for _ in 1..REANCHOR_EMPTY_POLLS {
            assert!(poll(&mut poller, &state).is_empty());
            assert_eq!(poller.target, Some(seq(11)), "not before the threshold");
        }
        assert!(poll(&mut poller, &state).is_empty());
        assert_eq!(poller.target, Some(seq(12)));
        assert_eq!(state.snapshot().ingest.state, IngestState::ReAnchoring);
        assert!(reported(&state, "re-anchored from volume 11 to 12"));
        assert_eq!(poll(&mut poller, &state), vec![key(12, 1, 'S')]);
    }

    #[test]
    fn a_stuck_volume_is_advanced_past_after_the_longer_threshold() {
        let bucket = FakeBucket::default();
        bucket.put_volume(SITE, 10, "SI");
        let (mut poller, state) = fake_poller(&bucket);
        assert_eq!(poll(&mut poller, &state).len(), 2);
        for _ in 1..STUCK_MID_VOLUME_EMPTY_POLLS {
            assert!(poll(&mut poller, &state).is_empty());
            assert_eq!(poller.target, Some(seq(10)), "not before the threshold");
        }
        assert!(poll(&mut poller, &state).is_empty());
        assert_eq!(poller.target, Some(seq(11)));
        assert!(reported(&state, "advanced past stalled volume 10 to 11"));
    }

    #[test]
    fn errors_go_retrying_then_stalled_then_polling_again_on_success() {
        let bucket = FakeBucket::default();
        bucket.put_volume(SITE, 5, "S");
        bucket.fail_next(STALLED_AFTER_CONSECUTIVE_ERRORS, || http_ingest::Error::Http { status: 503 });
        // Long enough between polls that each status is held well past the
        // harness's 5 ms sampling.
        let (mut driver, state) = run_poller(&bucket, Duration::from_millis(100), 32, None);
        let status = || state.snapshot().ingest;
        for attempts in 1..STALLED_AFTER_CONSECUTIVE_ERRORS {
            driver.wait_until(&format!("Retrying {{ attempts: {attempts} }}"), || {
                status().state == IngestState::Retrying { attempts }
            });
        }
        driver.wait_until("Stalled", || status().state == IngestState::Stalled);
        assert_eq!(status().last_error, Some(IngestErrorKind::Http { status: 503 }), "typed");
        assert!(status().last_success.is_none());

        assert_eq!(driver.next(), key(5, 1, 'S'));
        driver.wait_until("Polling", || status().state == IngestState::Polling);
        assert!(status().last_success.is_some());
        driver.stop();
    }

    #[test]
    fn run_returns_promptly_on_shutdown_while_sleeping() {
        let bucket = FakeBucket::default();
        bucket.put_volume(SITE, 5, "S");
        let (mut driver, _state) = run_poller(&bucket, Duration::from_secs(60), 32, None);
        driver.next();
        let ((), took) = driver.stop();
        assert!(took < Duration::from_secs(1), "{took:?}");
    }

    #[test]
    fn run_returns_promptly_on_shutdown_during_a_request_that_never_answers() {
        let bucket = FakeBucket::default();
        bucket.hang(true);
        let (driver, _state) = run_poller(&bucket, Duration::from_millis(10), 32, None);
        driver.wait_until("a request in flight", || !bucket.requests().is_empty());
        let ((), took) = driver.stop();
        assert!(took < Duration::from_secs(1), "{took:?}");
    }

    #[test]
    fn run_returns_when_its_consumer_is_gone() {
        let bucket = FakeBucket::default();
        bucket.put_volume(SITE, 5, "SII");
        let (mut driver, _state) = run_poller(&bucket, Duration::from_millis(10), 1, None);
        driver.drop_consumer();
        driver.join();
    }

    // dependency-inventory-remediation.md W1: cold-start acquisition latency (its E-03 and E-10). Live-network timing
    // tests, `#[ignore]`d so `cargo test` never dials out. Run with:
    //
    //   cargo test -p radar-workstation -- --ignored --nocapture
    //
    // Each test prints one structured line so results can be pasted into
    // docs/archive/plans/dependency-inventory-remediation.md's Results section. Kept
    // as unit tests in this module (not `tests/`) because `poll_once`,
    // `list_all_keys_after`, and `list_volume_folders` are private —
    // measuring through a public seam would mean re-implementing this logic,
    // which would violate DRY and measure a copy of the code rather than
    // the code itself. Same rationale as `http-ingest`'s wire tests living
    // in `src/` (ADR-0014 erratum item 5).

    const LIVE_TEST_SITE: &str = "KDOX";

    #[test]
    #[ignore]
    fn cold_start_listing_size() {
        let client = http_ingest::S3Client::new(http_ingest::Bucket::Chunks);
        let (app_state, status) = app_state_with(RetentionPolicy::default());
        let mut poller = S3Poller::new(LIVE_TEST_SITE, client, status);
        let prefix = format!("{}/", poller.site_id);

        let start = Instant::now();
        let folders = list_volume_folders(&mut poller.client, &app_state, &prefix).expect("list folders");
        let t_list = start.elapsed();

        let window = VolumeWindow::from_listing(&folders);
        println!(
            "cold_start_listing_size: volume_folders={} window={window:?} t_list={t_list:?}",
            folders.len()
        );
    }

    #[test]
    #[ignore]
    fn cold_start_poll_once_latency() {
        let client = http_ingest::S3Client::new(http_ingest::Bucket::Chunks);
        let (app_state, status) = app_state_with(RetentionPolicy::default());
        let mut poller = S3Poller::new(LIVE_TEST_SITE, client, status);

        let total_start = Instant::now();
        let mut envelopes = Vec::new();
        poll_into(&mut poller, &app_state, &mut envelopes).expect("poll_once");
        let total = total_start.elapsed();

        println!(
            "cold_start_poll_once_latency: volume={:?} chunks={} total={total:?}",
            poller.last_completed_volume,
            envelopes.len()
        );
    }

    /// The kernel's peak resident set for this process (`VmHWM`), in KiB.
    fn peak_rss_kib() -> Option<u64> {
        let status = std::fs::read_to_string("/proc/self/status").ok()?;
        let line = status.lines().find(|l| l.starts_with("VmHWM:"))?;
        line.split_whitespace().nth(1)?.parse().ok()
    }

    /// The launch phase a first-sweep measurement started at: the newest volume folder and how
    /// many chunks it held just before `Pipeline::spawn`, listed on the
    /// harness's own client with the poller's own listing functions.
    struct LaunchPhase {
        volume: VolumeSeq,
        chunks: usize,
        /// The volume's first key's timestamp, Unix seconds; `None` for an
        /// empty folder.
        start_unix: Option<i64>,
    }

    fn launch_phase() -> LaunchPhase {
        let mut client = http_ingest::S3Client::new(http_ingest::Bucket::Chunks);
        let (app_state, _status) = app_state_with(RetentionPolicy::default());
        let prefix = format!("{LIVE_TEST_SITE}/");
        let folders = list_volume_folders(&mut client, &app_state, &prefix).expect("list folders");
        let volume = cold_start_target(&folders);
        let (keys, _pages) =
            list_all_keys_after(&mut client, &format!("{prefix}{volume}/"), None).expect("list newest volume");
        LaunchPhase { volume, chunks: keys.len(), start_unix: keys.first().map(|k| key_unix_secs(k)) }
    }

    /// A volume whose scan time is within this of the launch phase's newest
    /// volume's first key is that volume. Far below the shortest VCP's
    /// volume duration (`vcp::nominal_volume_duration(12)`, 252 s), so the
    /// previous and next volumes are never mistaken for it.
    const SAME_VOLUME_TOLERANCE_SECS: i64 = 60;

    /// Where the first visible sweep came from: each distinct volume behind
    /// `sweeps`, its VCP, its offset from `phase`'s newest volume, and whether that
    /// makes it the live volume, an older one (backfill), or a newer one (a
    /// roll-over between the launch-phase listing and the cold start).
    fn first_sweep_origin(sweeps: &[crate::state::DisplaySweep], phase: &LaunchPhase) -> String {
        let mut volumes: Vec<_> = sweeps.iter().map(|s| (s.volume, s.vcp_number)).collect();
        volumes.dedup();
        let origins: Vec<String> = volumes
            .iter()
            .map(|(v, vcp)| {
                let scan = crate::time::unix_secs_from_nexrad(v.julian_date, v.scan_time_ms);
                let delta = phase.start_unix.map(|start| scan - start);
                let origin = match delta {
                    None => "unknown",
                    Some(d) if d.abs() <= SAME_VOLUME_TOLERANCE_SECS => "live",
                    Some(d) if d < 0 => "backfill",
                    Some(_) => "roll-over (newer than the launch-phase volume)",
                };
                format!("{v:?} vcp={vcp} delta={delta:?}s {origin}")
            })
            .collect();
        origins.join("; ")
    }

    /// One measured launch.
    struct LaunchRun {
        phase: LaunchPhase,
        first_sweep: Option<Duration>,
        origin: Option<String>,
        elapsed: Duration,
        state: Arc<AppState>,
    }

    /// The first-sweep measurement harness (`#[ignore]`d): records the
    /// launch phase, spawns the production `Pipeline` for `policy` with
    /// launch backfill on or off, and samples the snapshot every 20 ms until
    /// `done` holds or `deadline` passes, then shuts the pipeline down.
    /// Times are from spawn; the 20 ms sample quantises `first_sweep` to
    /// +0–20 ms.
    fn measure_launch(
        policy: RetentionPolicy,
        backfill: bool,
        deadline: Duration,
        done: impl Fn(&crate::state::StateSnapshot) -> bool,
    ) -> LaunchRun {
        let site = crate::sites::by_id(LIVE_TEST_SITE).expect("site in bundled table");
        let (state, status) = app_state_with(policy);
        let phase = launch_phase();

        let start = Instant::now();
        let pipeline = crate::pipeline::Pipeline::spawn(
            site,
            Arc::clone(&state),
            status,
            DEFAULT_POLL_INTERVAL,
            policy.backfill_volumes(backfill),
        )
        .expect("pipeline threads");

        let (mut first_sweep, mut origin) = (None, None);
        loop {
            let snapshot = state.snapshot();
            if first_sweep.is_none() && !snapshot.sweeps.is_empty() {
                first_sweep = Some(start.elapsed());
                origin = Some(first_sweep_origin(&snapshot.sweeps, &phase));
            }
            if done(&snapshot) || start.elapsed() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let elapsed = start.elapsed();
        pipeline.shutdown();
        LaunchRun { phase, first_sweep, origin, elapsed, state }
    }

    /// ADR-0033's measurement: a `history.frames = 12` launch backfill
    /// through the production `Pipeline::spawn`, timed from spawn, with
    /// time-to-first-sweep and its origin alongside it, and the process's
    /// peak RSS against "< 200 MB + `history.budget_mb`". No GPU in this
    /// process, so the RSS is the pipeline and ring alone — the windowed app
    /// adds driver mappings on top (ADR-0030). Run with:
    ///
    ///   cargo test -p radar-workstation --lib -- --ignored --nocapture backfill_twelve_frames
    #[test]
    #[ignore]
    fn backfill_twelve_frames_latency_and_peak_rss() {
        use crate::state::history::DEFAULT_HISTORY_BUDGET_BYTES;

        let policy = RetentionPolicy { frames: 12, budget_bytes: DEFAULT_HISTORY_BUDGET_BYTES };
        let deadline = Duration::from_secs(15 * 60);
        let run = measure_launch(policy, true, deadline, |s| s.ingest.backfill == BackfillStatus::Complete);

        let snapshot = run.state.snapshot();
        let hist_mib = snapshot.frames.iter().map(|f| f.bytes()).sum::<usize>() / (1024 * 1024);
        let peak_rss_mib = peak_rss_kib().map(|k| k / 1024);
        let events = run.state.recent_events(8);

        println!(
            "backfill_twelve_frames_latency_and_peak_rss: launch_volume={} launch_chunks={} \
             first_sweep={:?} origin={:?} backfill_complete={:?} frames={} hist={hist_mib}MiB \
             peak_rss={peak_rss_mib:?}MiB target_rss_mib={} stop={:?} events={events:?}",
            run.phase.volume,
            run.phase.chunks,
            run.first_sweep,
            run.origin,
            run.elapsed,
            snapshot.frames.len(),
            200 + DEFAULT_HISTORY_BUDGET_BYTES / (1024 * 1024),
            snapshot.ingest.backfill,
        );
        assert_eq!(snapshot.ingest.backfill, BackfillStatus::Complete, "backfill did not finish in {deadline:?}");
    }

    /// The same harness with launch backfill off, ending at the first sweep
    /// (ADR-0033 §9.6). Launched before elevation 1 has closed, it waits on
    /// the radar (ADR-0033 §9.3), hence the 120 s deadline.
    /// Run with:
    ///
    ///   cargo test -p radar-workstation --lib -- --ignored --nocapture first_sweep_live_only
    #[test]
    #[ignore]
    fn first_sweep_live_only() {
        use crate::state::history::DEFAULT_HISTORY_BUDGET_BYTES;

        let policy = RetentionPolicy { frames: 12, budget_bytes: DEFAULT_HISTORY_BUDGET_BYTES };
        let deadline = Duration::from_secs(120);
        let run = measure_launch(policy, false, deadline, |s| !s.sweeps.is_empty());

        println!(
            "first_sweep_live_only: launch_volume={} launch_chunks={} first_sweep={:?} origin={:?}",
            run.phase.volume, run.phase.chunks, run.first_sweep, run.origin,
        );
        assert!(run.first_sweep.is_some(), "no sweep in {deadline:?}");
    }

    #[test]
    #[ignore]
    fn steady_state_poll_latency() {
        let client = http_ingest::S3Client::new(http_ingest::Bucket::Chunks);
        let (app_state, status) = app_state_with(RetentionPolicy::default());
        let mut poller = S3Poller::new(LIVE_TEST_SITE, client, status);

        let (mut first, mut second, mut third) = (Vec::new(), Vec::new(), Vec::new());
        poll_into(&mut poller, &app_state, &mut first).expect("poll 1 (cold start)");

        std::thread::sleep(DEFAULT_POLL_INTERVAL);
        let start2 = Instant::now();
        poll_into(&mut poller, &app_state, &mut second).expect("poll 2");
        let t2 = start2.elapsed();

        std::thread::sleep(DEFAULT_POLL_INTERVAL);
        let start3 = Instant::now();
        poll_into(&mut poller, &app_state, &mut third).expect("poll 3");
        let t3 = start3.elapsed();

        println!(
            "steady_state_poll_latency: poll2_chunks={} poll2_time={t2:?} poll3_chunks={} poll3_time={t3:?}",
            second.len(),
            third.len()
        );
    }

    #[test]
    #[ignore]
    fn keepalive_amortization() {
        let mut client = http_ingest::S3Client::new(http_ingest::Bucket::Chunks);
        let listing = client
            .list_prefix(&format!("{LIVE_TEST_SITE}/"), None, None, None)
            .expect("list");
        let page = parse_list_xml(&listing).expect("parse");
        let key = page.keys.first().expect("at least one key in listing");

        let first_start = Instant::now();
        let _ = client.get_object(key).expect("first fetch");
        let first = first_start.elapsed();

        let mut subsequent = Vec::new();
        for _ in 0..4 {
            let start = Instant::now();
            let _ = client.get_object(key).expect("subsequent fetch");
            subsequent.push(start.elapsed());
        }

        println!("keepalive_amortization: first={first:?} subsequent={subsequent:?}");
    }

    /// stage-2-make-the-application-exist.md S2-W3 §5.3: lists the chunk bucket's top-level `CommonPrefixes`
    /// (site codes) and diffs them against the bundled site table
    /// (`crate::sites::all()`), reusing this module's own listing/pagination
    /// machinery rather than re-implementing it. Reports mismatches in
    /// either direction rather than asserting equality — the chunk bucket
    /// only reflects sites that have delivered a chunk within its retention
    /// window (observed ~48 h), and a handful of bundled sites (overseas
    /// DoD-operated radars) may not publish to it at all, so a mismatch
    /// here is a prompt for a human to investigate, not necessarily a bug.
    /// Turns "is our site list current?" from an opinion into a command —
    /// run with `cargo test -p radar-workstation -- --ignored --nocapture
    /// bucket_site_prefixes_match_bundled_site_list`.
    #[test]
    #[ignore]
    fn bucket_site_prefixes_match_bundled_site_list() {
        let mut client = http_ingest::S3Client::new(http_ingest::Bucket::Chunks);
        let mut bucket_sites = std::collections::BTreeSet::new();
        let mut continuation_token: Option<String> = None;

        loop {
            let body = client
                .list_prefix("", None, continuation_token.as_deref(), Some("/"))
                    .expect("list bucket root");
            let page = parse_list_xml(&body).expect("parse bucket root listing");
            for prefix in &page.common_prefixes {
                if let Some(site) = prefix.strip_suffix('/') {
                    bucket_sites.insert(site.to_string());
                }
            }
            if !page.is_truncated {
                break;
            }
            continuation_token = page.next_token;
        }

        let bundled: std::collections::BTreeSet<&str> = crate::sites::all().iter().map(|s| s.id).collect();
        let missing_from_table: Vec<&String> =
            bucket_sites.iter().filter(|s| !bundled.contains(s.as_str())).collect();
        let missing_from_bucket: Vec<&&str> =
            bundled.iter().filter(|s| !bucket_sites.contains(**s)).collect();

        println!(
            "bucket_site_prefixes_match_bundled_site_list: bucket_sites={} bundled_sites={} \
             in_bucket_not_in_table={missing_from_table:?} in_table_not_in_bucket={missing_from_bucket:?}",
            bucket_sites.len(),
            bundled.len(),
        );
    }

    /// stage-0-1-close-the-acquisition-path.md S1-W3a, against the real bucket. Forces the poller's target one
    /// volume past whatever currently exists (indistinguishable, from the
    /// poller's perspective, from a target that will never materialize —
    /// a genuine permanent gap can't be manufactured against a live site
    /// that's actually producing volumes) and polls in a loop at the real
    /// 5s cadence. The property under test is the one the historical bug
    /// violated: the poller must not get stuck polling a directory
    /// forever. It doesn't matter here whether the forced volume resolves
    /// by arriving normally or via `apply_recovery`'s re-anchor path (that
    /// specific branch is what the pure `next_target` unit tests above
    /// verify); what matters live is that `last_completed_volume` reaches
    /// or passes `forced_target` within a generous deadline rather than
    /// stalling. Slow — bounded by how long the site's VCP takes to
    /// produce another volume or two, not by a fixed poll count.
    #[test]
    #[ignore]
    fn does_not_stall_when_forced_past_the_newest_real_volume() {
        let client = http_ingest::S3Client::new(http_ingest::Bucket::Chunks);
        let (app_state, status) = app_state_with(RetentionPolicy::default());
        let mut poller = S3Poller::new(LIVE_TEST_SITE, client, status);
        let prefix = format!("{}/", poller.site_id);

        let folders = list_volume_folders(&mut poller.client, &app_state, &prefix).expect("list folders");
        let newest_at_start =
            VolumeWindow::from_listing(&folders).expect("at least one volume folder").newest();
        // One past the newest real volume — indistinguishable, from the
        // poller's perspective, from a target that will never materialize.
        let forced_target = newest_at_start.succ();
        poller.target = Some(forced_target);
        poller.last_completed_volume = Some(newest_at_start);

        let start = Instant::now();
        let deadline = Duration::from_secs(20 * 60);
        let mut scheduled = Instant::now();

        // "Did not stall" == the target moved off `forced_target`, whether by
        // the volume arriving normally or by `apply_recovery` re-anchoring.
        let progressed = loop {
            std::thread::sleep(scheduled.saturating_duration_since(Instant::now()));
            poll_into(&mut poller, &app_state, &mut Vec::new()).expect("poll_once");
            scheduled = next_poll(scheduled, DEFAULT_POLL_INTERVAL, Instant::now());
            if poller.target != Some(forced_target) {
                break true;
            }
            if start.elapsed() > deadline {
                break false;
            }
        };

        println!(
            "does_not_stall_when_forced_past_the_newest_real_volume: newest_at_start={newest_at_start} \
             forced_target={forced_target} progressed={progressed} elapsed={:?} \
             target={:?} last_completed_volume={:?}",
            start.elapsed(),
            poller.target,
            poller.last_completed_volume
        );
        assert!(progressed, "poller stalled past {deadline:?} without leaving {forced_target}");
    }

    /// Parses a chunk key's fixed-width `YYYYMMDD-HHMMSS` prefix into Unix
    /// seconds.
    fn key_unix_secs(key: &str) -> i64 {
        let name = key.rsplit('/').next().expect("key has a final path component");
        let mut parts = name.split('-');
        let date = parts.next().expect("YYYYMMDD field");
        let time = parts.next().expect("HHMMSS field");
        let civil = (
            date[0..4].parse().expect("year"),
            date[4..6].parse().expect("month"),
            date[6..8].parse().expect("day"),
            time[0..2].parse().expect("hour"),
            time[2..4].parse().expect("minute"),
            time[4..6].parse().expect("second"),
        );
        crate::time::unix_secs_from_civil(civil)
    }

    /// How many seconds ago a chunk key's timestamp was (negative if it is
    /// in the future).
    fn newest_key_age_secs(key: &str) -> i64 {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("wall clock after the epoch")
            .as_secs() as i64;
        now - key_unix_secs(key)
    }

    /// Parent A5. Lists the real volume folders, asserts every one is inside
    /// the observed `1..=999` cycle (the tripwire for the stage-6a-part-a-stale-data.md §2.2 assumption),
    /// and asserts the cold-start anchor's newest object is within one VCP
    /// cycle of now — a generous bound that still fails hard on a wrap-
    /// anchoring regression (a ~21-hour-old anchor).
    #[test]
    #[ignore]
    fn cold_start_anchor_is_within_one_vcp_cycle_of_now() {
        let client = http_ingest::S3Client::new(http_ingest::Bucket::Chunks);
        let (app_state, status) = app_state_with(RetentionPolicy::default());
        let mut poller = S3Poller::new(LIVE_TEST_SITE, client, status);
        let prefix = format!("{}/", poller.site_id);

        let folders = list_volume_folders(&mut poller.client, &app_state, &prefix).expect("list folders");
        for f in &folders {
            assert!(
                (1..=999).contains(&f.get()),
                "folder {f} is outside the observed 1..=999 cycle — the bucket's numbering changed"
            );
        }

        let window = VolumeWindow::from_listing(&folders).expect("at least one folder");
        let anchor = cold_start_target(&folders);
        let (keys, _pages) = list_all_keys_after(&mut poller.client, &format!("{prefix}{anchor}/"), None)
            .expect("list anchor keys");
        let newest_key = keys.last().expect("anchor directory has at least one key");
        let age = newest_key_age_secs(newest_key);
        let bound = 2 * crate::vcp::nominal_volume_duration(35).as_secs() as i64;

        println!(
            "cold_start_anchor_is_within_one_vcp_cycle_of_now: folder_count={} oldest={} newest={} \
             largest_gap={} anchor={anchor} newest_key={newest_key} age={age}s bound={bound}s",
            folders.len(),
            window.oldest(),
            window.newest(),
            window.largest_gap(),
        );
        assert!(
            age.abs() <= bound,
            "cold-start anchor {anchor} is {age}s old (bound {bound}s) — a wrap-anchoring regression"
        );
    }
}
