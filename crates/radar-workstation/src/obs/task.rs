//! The surface-observation poll task (ADR-0035 §5).
//! Supervised by `pipeline` as its own unit (`TaskKind::Obs`); spawned only
//! on the windowed path and only when `obs.enabled` is set (ADR-0035 §2).
//!
//! Runs on its own thread (`rw-obs`). Start: load and place the station
//! table (an empty placement means no fetch, ever). Then one launch fetch
//! covering the loop window, and a fetch every five minutes: batches of
//! station ids, one after another on one keep-alive connection, decoded,
//! then applied with one short write lock. The sleeps wait on the shutdown
//! signal (`rt::Shutdown`), and a request in flight is ended by the client's
//! abort handle, which `Pipeline::shutdown` aborts.
//!
//! **Batching against AWC's silent cap (ADR-0035 §5).** AWC answers at most 400
//! entries and says nothing when it truncates — a truncated response is a
//! plain 200 with exactly 400 lines. So a response with ≥ 400 lines is
//! treated as possibly truncated: its batch is halved and each half fetched
//! once more; a half still at the cap raises `ObsResponseAtCap`.

use std::hash::{Hash, Hasher};
use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bytes::Bytes;

use super::metar::{self, Report};
use super::stations::{self, LoadReport};
use super::store::{ObsInfo, ObsUpdate, MAX_REPORT_AGE_SECS};
use super::PlacedStation;
use crate::event::Event;
use crate::rt::Shutdown;
use crate::sites::Site;
use crate::state::AppState;

/// ADR-0035 §5: METARs are hourly, but specials matter during severe weather.
pub const POLL_INTERVAL: Duration = Duration::from_secs(5 * 60);
/// Ids per request (ADR-0035 §5): the busiest-hour batch mean was 5.5 reports per
/// station over 30 days, so 40 ids at `hours=1` is ~220 reports against the
/// 400 cap, and the densest measured site (KLOT, 312 stations) is 8 requests.
pub const BATCH: usize = 40;
pub const POLL_HOURS: u8 = 1;
/// The launch fetch's window (ADR-0035 §5, as calibrated): 2 h covers the
/// default 12-volume loop plus the 90-minute report lookback for hourly
/// stations, at the same 8 requests at KLOT; 3 h would need 13.
pub const LAUNCH_HOURS: u8 = 2;
/// Between consecutive requests of one poll: keeps a launch of several
/// instances at once inside AWC's 100 requests / minute.
pub const REQUEST_GAP: Duration = Duration::from_secs(1);
/// AWC's per-response entry cap.
pub const AWC_CAP: usize = 400;

/// Where METAR text comes from. `http_ingest::AwcClient` in production; the
/// offline tests script one. Blocking, like `ingest::store::ChunkStore`.
pub trait MetarSource: Send {
    fn metar(&mut self, ids: &[&str], hours: u8) -> Result<Bytes, http_ingest::Error>;
}

impl MetarSource for http_ingest::AwcClient {
    fn metar(&mut self, ids: &[&str], hours: u8) -> Result<Bytes, http_ingest::Error> {
        http_ingest::AwcClient::metar(self, ids, hours)
    }
}

#[derive(Debug, Clone)]
pub struct TaskConfig {
    pub site: &'static Site,
    /// The operator's station file (`stations::user_path()`), if any.
    pub user_path: Option<PathBuf>,
    /// Reports older than this, by wall clock, are evicted (ADR-0035 §6): the loop
    /// window plus the 90-minute lookback.
    pub retain_secs: i64,
    pub poll_interval: Duration,
    pub request_gap: Duration,
    /// Wall-clock Unix seconds — `DDHHMMZ` resolution and eviction. A
    /// function so tests can pin it.
    pub now_unix: fn() -> i64,
}

fn wall_clock_unix() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

impl TaskConfig {
    /// Production settings. `history_frames` is `history.frames`: retention
    /// covers that many volumes at the longest VCP cycle (10 min), plus the
    /// lookback.
    pub fn new(site: &'static Site, history_frames: usize) -> Self {
        Self {
            site,
            user_path: stations::user_path(),
            retain_secs: history_frames as i64 * 600 + MAX_REPORT_AGE_SECS,
            poll_interval: POLL_INTERVAL,
            request_gap: REQUEST_GAP,
            now_unix: wall_clock_unix,
        }
    }
}

/// Load and place the station table (ADR-0035 §4, §7), reporting what it found.
fn load_and_place(cfg: &TaskConfig) -> (Vec<PlacedStation>, LoadReport, Vec<Event>) {
    let (table, report, mut events) = stations::load(cfg.user_path.as_deref());
    let (placed, dropped) = super::place(table.values(), cfg.site);
    if dropped > 0 {
        events.push(Event::ObsStationsDropped { dropped });
    }
    if placed.is_empty() {
        events.push(Event::StationTableEmpty);
    }
    (placed, report, events)
}

fn info_from(report: &LoadReport) -> ObsInfo {
    ObsInfo {
        table_len: report.table_len,
        user_path: report.user_path.clone(),
        user_file_read: report.user_file_read,
        user_accepted: report.merge.accepted,
        user_removed: report.merge.removed,
        user_rejected: report.rejected,
        user_first_rejected: report.first_rejected.clone(),
        replaced_builtin: report.merge.replaced_builtin,
        ..ObsInfo::default()
    }
}

/// Runs until `shutdown` (or at once, when no station is in range).
pub fn run<S: MetarSource>(mut source: S, cfg: TaskConfig, state: &AppState, shutdown: &Shutdown) {
    let (placed, report, events) = load_and_place(&cfg);
    for event in events {
        state.report(event);
    }
    let ids: Vec<String> = placed.iter().map(|s| s.id.as_str().to_string()).collect();
    state.apply_obs(ObsUpdate::Stations { stations: placed.into(), info: info_from(&report) });
    if ids.is_empty() {
        return;
    }

    let mut hours = LAUNCH_HOURS;
    let mut last_hash: Option<u64> = None;
    let mut last_undecodable = 0usize;
    loop {
        let Some(outcome) = poll(&mut source, &ids, hours, &cfg, state, shutdown) else { return };
        hours = POLL_HOURS;
        let at = Instant::now();

        let hash = {
            let mut h = std::collections::hash_map::DefaultHasher::new();
            outcome.bodies.hash(&mut h);
            h.finish()
        };
        if outcome.error.is_none() && last_hash == Some(hash) {
            state.apply_obs(ObsUpdate::Unchanged { at });
        } else if !outcome.bodies.is_empty() {
            let now_unix = (cfg.now_unix)();
            let decoded = decode_all(&outcome.bodies, now_unix);
            if decoded.undecodable != last_undecodable {
                if let (true, Some(sample)) = (decoded.undecodable > 0, &decoded.sample) {
                    state.report(Event::ObsReportsUndecodable { count: decoded.undecodable, sample: sample.clone() });
                }
                last_undecodable = decoded.undecodable;
            }
            state.apply_obs(ObsUpdate::Reports {
                reports: decoded.reports,
                undecodable: decoded.undecodable,
                undecodable_sample: decoded.sample,
                skipped_tokens: decoded.skipped_tokens,
                evict_before_unix: now_unix - cfg.retain_secs,
                at,
            });
        }
        match outcome.error {
            Some(reason) => {
                state.report(Event::ObsFetchFailed { reason: reason.clone() });
                state.apply_obs(ObsUpdate::Failed { reason });
                // A failed poll is never "unchanged" from the next one.
                last_hash = None;
            }
            None => last_hash = Some(hash),
        }

        if shutdown.sleep(cfg.poll_interval).is_none() {
            return;
        }
    }
}

struct PollOutcome {
    /// Every body fetched, in request order.
    bodies: Vec<Bytes>,
    /// The first failure; the poll stops there, and what came before it is
    /// still applied.
    error: Option<String>,
}

fn line_count(body: &[u8]) -> usize {
    body.split(|&b| b == b'\n').filter(|l| !l.iter().all(u8::is_ascii_whitespace)).count()
}

/// One poll: every batch in sequence, with the halving retry. `None` on
/// shutdown.
fn poll<S: MetarSource>(
    source: &mut S,
    ids: &[String],
    hours: u8,
    cfg: &TaskConfig,
    state: &AppState,
    shutdown: &Shutdown,
) -> Option<PollOutcome> {
    let mut out = PollOutcome { bodies: Vec::new(), error: None };
    let mut first = true;
    for batch in ids.chunks(BATCH) {
        let body = match fetch(source, batch, hours, cfg, &mut first, shutdown)? {
            Ok(b) => b,
            Err(e) => {
                out.error = Some(e.to_string());
                return Some(out);
            }
        };
        if line_count(&body) < AWC_CAP || batch.len() < 2 {
            if line_count(&body) >= AWC_CAP {
                state.report(Event::ObsResponseAtCap { batch_len: batch.len() });
            }
            out.bodies.push(body);
            continue;
        }
        // Possibly truncated: halve and fetch each half once.
        let (a, b) = batch.split_at(batch.len() / 2);
        for half in [a, b] {
            match fetch(source, half, hours, cfg, &mut first, shutdown)? {
                Ok(body) => {
                    if line_count(&body) >= AWC_CAP {
                        state.report(Event::ObsResponseAtCap { batch_len: half.len() });
                    }
                    out.bodies.push(body);
                }
                Err(e) => {
                    out.error = Some(e.to_string());
                    return Some(out);
                }
            }
        }
    }
    Some(out)
}

/// One request, after the inter-request gap (not before a poll's first).
/// `None` on shutdown, including a request that failed because shutdown
/// aborted it: that is not a fetch failure (ADR-0036 §5).
fn fetch<S: MetarSource>(
    source: &mut S,
    ids: &[String],
    hours: u8,
    cfg: &TaskConfig,
    first: &mut bool,
    shutdown: &Shutdown,
) -> Option<Result<Bytes, http_ingest::Error>> {
    if !std::mem::take(first) {
        shutdown.sleep(cfg.request_gap)?;
    }
    let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
    let outcome = source.metar(&ids, hours);
    if outcome.is_err() && shutdown.is_set() {
        return None;
    }
    Some(outcome)
}

#[derive(Debug, Default)]
pub struct Decoded {
    pub reports: Vec<Report>,
    pub undecodable: usize,
    pub sample: Option<String>,
    pub skipped_tokens: usize,
}

/// Decode every non-blank line of every body (ADR-0035 §3). Pure; never panics.
pub fn decode_all(bodies: &[Bytes], now_unix: i64) -> Decoded {
    let mut out = Decoded::default();
    for body in bodies {
        let text = String::from_utf8_lossy(body);
        for line in text.lines().filter(|l| !l.trim().is_empty()) {
            match metar::decode(line, now_unix) {
                Ok(r) => {
                    out.skipped_tokens += r.skipped_tokens as usize;
                    out.reports.push(r);
                }
                Err(_) => {
                    out.undecodable += 1;
                    if out.sample.is_none() {
                        out.sample = Some(line.chars().take(80).collect());
                    }
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};
    use std::thread::JoinHandle;

    use http_ingest::AbortHandle;

    use super::*;
    use crate::test_support::join_within;

    const NOW: i64 = 1_795_829_400; // 2026-11-28 01:30Z

    fn now() -> i64 {
        NOW
    }

    #[derive(Clone)]
    enum Reply {
        Body(&'static str),
        Owned(String),
        Fail(u16),
    }

    /// A scripted METAR source: one reply per request, in order; records
    /// every request's id count and hours. Past the script it never answers:
    /// it blocks until `abort` is aborted, as a real client's request would.
    struct Scripted {
        replies: Arc<Mutex<VecDeque<Reply>>>,
        requests: Arc<Mutex<Vec<(usize, u8)>>>,
        abort: AbortHandle,
    }

    impl MetarSource for Scripted {
        fn metar(&mut self, ids: &[&str], hours: u8) -> Result<Bytes, http_ingest::Error> {
            self.requests.lock().unwrap().push((ids.len(), hours));
            let reply = self.replies.lock().unwrap().pop_front();
            match reply {
                Some(Reply::Body(b)) => Ok(Bytes::from_static(b.as_bytes())),
                Some(Reply::Owned(b)) => Ok(Bytes::from(b)),
                Some(Reply::Fail(status)) => Err(http_ingest::Error::Http { status }),
                None => {
                    while !self.abort.is_aborted() {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    Err(http_ingest::Error::Aborted)
                }
            }
        }
    }

    fn user_file(name: &str, text: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("radar-workstation-obs-task-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(name);
        std::fs::write(&path, text).unwrap();
        path
    }

    fn cfg(user: &str, text: &str) -> TaskConfig {
        TaskConfig {
            site: crate::sites::by_id("KDOX").unwrap(),
            user_path: Some(user_file(user, text)),
            retain_secs: 4 * 3600,
            poll_interval: Duration::from_millis(30),
            request_gap: Duration::ZERO,
            now_unix: now,
        }
    }

    /// `run` on its own thread, as `Pipeline::spawn_obs` runs it.
    struct Harness {
        state: Arc<AppState>,
        requests: Arc<Mutex<Vec<(usize, u8)>>>,
        shutdown: crate::rt::ShutdownTrigger,
        abort: AbortHandle,
        task: JoinHandle<()>,
    }

    impl Harness {
        /// Stops the task the way `Pipeline::shutdown` does — trigger, then
        /// abort — and joins it within `within`.
        fn stop(self, within: Duration) {
            self.shutdown.trigger();
            self.abort.abort();
            join_within(self.task, within, "the obs task to stop");
        }
    }

    fn start(cfg: TaskConfig, replies: Vec<Reply>) -> Harness {
        let state = crate::test_support::app_state();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let abort = AbortHandle::new();
        let source = Scripted {
            replies: Arc::new(Mutex::new(replies.into())),
            requests: Arc::clone(&requests),
            abort: abort.clone(),
        };
        let (shutdown, observer) = crate::rt::shutdown();
        let task_state = Arc::clone(&state);
        let task = crate::rt::spawn("rw-test-obs", move || run(source, cfg, &task_state, &observer)).expect("obs thread");
        Harness { state, requests, shutdown, abort, task }
    }

    /// Waits (up to 5 s) until `f` holds for the obs state.
    fn wait_until(state: &AppState, what: &str, f: impl Fn(&crate::obs::ObsState) -> bool) {
        crate::test_support::wait_until(Duration::from_secs(5), what, || f(&state.snapshot().obs));
    }

    /// Only the two Dover-area stations: one batch per poll.
    const TWO: &str = "replace-builtin\nKDOV 39.13 -75.465 1 DOVER\nKILG 39.68 -75.607 1 WILMINGTON\n";

    #[test]
    fn new_data_then_a_503_then_garbage_then_a_prompt_shutdown() {
        let h = start(
            cfg("sequence.txt", TWO),
            vec![
                Reply::Body("METAR KDOV 280055Z AUTO 23011KT 10SM SCT075 08/02 A2959\nMETAR KILG 280051Z AUTO 23009KT 10SM OVC050 08/02 A2958\n"),
                Reply::Fail(503),
                Reply::Body("\u{0}\u{1}garbage\nMETAR\n\u{ff}\u{fe}\nMETAR KDOV 280125Z AUTO 23011KT\n"),
            ],
        );
        wait_until(&h.state, "two stations reporting", |o| o.reporting() == 2);
        wait_until(&h.state, "the 503", |o| o.last_error.is_some());
        let obs = h.state.snapshot().obs;
        assert_eq!(obs.reporting(), 2, "the last good reports are kept");
        assert_eq!(obs.consecutive_failures, 1);
        wait_until(&h.state, "the garbage poll", |o| o.info.undecodable == 3);
        let obs = h.state.snapshot().obs;
        assert!(obs.last_error.is_none(), "a success clears the error");
        assert_eq!(obs.reports.values().map(Vec::len).sum::<usize>(), 3, "the one good line of the garbage poll landed");

        assert_eq!(h.requests.lock().unwrap()[0], (2, LAUNCH_HOURS), "the launch fetch covers the loop window");
        assert_eq!(h.requests.lock().unwrap()[1], (2, POLL_HOURS));

        // The script is exhausted: the next request never answers. Shutdown
        // during it (or the sleep) must still be prompt.
        h.stop(Duration::from_secs(2));
    }

    #[test]
    fn an_identical_poll_moves_only_last_success() {
        const BODY: &str = "METAR KDOV 280055Z AUTO 23011KT\n";
        let h = start(cfg("unchanged.txt", TWO), vec![Reply::Body(BODY), Reply::Body(BODY), Reply::Body(BODY)]);
        wait_until(&h.state, "first poll", |o| o.reporting() == 1);
        let revision = h.state.snapshot().obs.revision;
        let first = h.state.snapshot().obs.last_success;
        wait_until(&h.state, "a later poll", |o| o.last_success != first);
        wait_until(&h.state, "the third poll", |_| h.requests.lock().unwrap().len() >= 3);
        assert_eq!(h.state.snapshot().obs.revision, revision, "an unchanged poll does not bump revision");
        h.stop(Duration::from_secs(5));
    }

    #[test]
    fn an_empty_table_never_fetches() {
        let far = "replace-builtin\nEGLL 51.47 -0.45 0 HEATHROW\n";
        let h = start(cfg("empty.txt", far), vec![Reply::Body("METAR EGLL 280050Z 24010KT\n")]);
        join_within(h.task, Duration::from_secs(2), "the task to return at once");
        assert!(h.requests.lock().unwrap().is_empty(), "no station in range: no request");
        let obs = h.state.snapshot().obs;
        assert!(obs.enabled && obs.stations.is_empty());
        assert!(h.state.recent_events(4).iter().any(|(_, e)| e.contains("no station")));
    }

    #[test]
    fn a_response_at_the_cap_is_halved_and_fetched_again_once() {
        let at_cap: String = (0..AWC_CAP).map(|i| format!("SPECI KDOV 2800{:02}Z 23011KT\n", i % 60)).collect();
        let h = start(
            cfg("cap.txt", TWO),
            vec![
                Reply::Owned(at_cap.clone()),
                Reply::Body("METAR KDOV 280055Z AUTO 23011KT\n"),
                Reply::Owned(at_cap),
            ],
        );
        wait_until(&h.state, "the halved poll", |_| h.requests.lock().unwrap().len() >= 3);
        wait_until(&h.state, "reports", |o| o.reporting() >= 1);
        let requests = h.requests.lock().unwrap().clone();
        assert_eq!(&requests[..3], &[(2, LAUNCH_HOURS), (1, LAUNCH_HOURS), (1, LAUNCH_HOURS)]);
        wait_until(&h.state, "the at-cap event", |_| h.state.recent_events(8).iter().any(|(_, e)| e.contains("400-report cap")));
        h.stop(Duration::from_secs(5));
    }

    #[test]
    fn decode_all_counts_and_samples_undecodable_lines() {
        let bodies = [Bytes::from_static(b"METAR KDOV 280055Z 23011KT\nnot a metar\n\nMETAR\n")];
        let d = decode_all(&bodies, NOW);
        assert_eq!((d.reports.len(), d.undecodable), (1, 2));
        assert_eq!(d.sample.as_deref(), Some("not a metar"));
    }

    #[test]
    fn production_retention_covers_the_loop_window_plus_the_lookback() {
        let c = TaskConfig::new(crate::sites::by_id("KDOX").unwrap(), 12);
        assert_eq!(c.retain_secs, 12 * 600 + 90 * 60);
        assert_eq!(c.poll_interval, Duration::from_secs(300));
    }
}
