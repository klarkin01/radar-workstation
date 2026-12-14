//! The observation store (ADR-0035 §6): per-station reports,
//! deduplicated, corrected, evicted, and selected at loop time. Pure — the
//! write lock and the clock live in `AppState::apply_obs`; everything here
//! is an ordinary unit test.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use super::{PlacedStation, Report, StationId};

/// A report older than this at the displayed time is not shown (ADR-0035 §6):
/// the hourly cycle plus reporting delay. One constant.
pub const MAX_REPORT_AGE_SECS: i64 = 90 * 60;
/// ADR-0035 §8: per station, the oldest are evicted past this.
pub const MAX_REPORTS_PER_STATION: usize = 64;

/// What the F1 obs block shows (ADR-0035 §2) — counts known once the table is
/// loaded and placed, plus the decode summary of the latest poll.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ObsInfo {
    /// Stations in the merged table.
    pub table_len: usize,
    pub user_path: Option<PathBuf>,
    pub user_file_read: bool,
    pub user_accepted: usize,
    pub user_removed: usize,
    pub user_rejected: usize,
    pub user_first_rejected: Vec<(usize, &'static str)>,
    pub replaced_builtin: bool,
    /// Lines the latest poll could not decode, and one of them.
    pub undecodable: usize,
    pub undecodable_sample: Option<String>,
    /// Unrecognised tokens skipped across the latest poll's reports.
    pub skipped_tokens: usize,
}

/// Everything the render loop reads about observations, behind
/// `AppState`'s own lock (ADR-0035 §6). Snapshotted as one `Arc` per frame.
#[derive(Debug, Clone, Default)]
pub struct ObsState {
    /// Placed once per site load, in declutter priority order.
    pub stations: Arc<[PlacedStation]>,
    /// Oldest → newest per station.
    pub reports: BTreeMap<StationId, Vec<Arc<Report>>>,
    /// Bumps when what can be drawn changed: stations, or a report inserted,
    /// corrected or evicted. Not on an unchanged poll.
    pub revision: u64,
    pub last_success: Option<Instant>,
    /// The latest poll's failure, cleared by the next success.
    pub last_error: Option<String>,
    pub consecutive_failures: u32,
    /// The obs task is running (`obs.enabled`, windowed). `false` draws and
    /// says nothing.
    pub enabled: bool,
    pub info: ObsInfo,
}

impl ObsState {
    /// Newest report time across every station, for the stale item.
    pub fn newest_report_unix(&self) -> Option<i64> {
        self.reports.values().filter_map(|v| v.last()).map(|r| r.obs_unix).max()
    }

    /// Stations with at least one report.
    pub fn reporting(&self) -> usize {
        self.reports.values().filter(|v| !v.is_empty()).count()
    }
}

/// Insert `report` into one station's list (oldest → newest). Returns
/// whether anything changed. Dedupe is by `(obs_unix, kind)`: a `COR`
/// replaces the report it corrects; an identical or uncorrected repeat is
/// ignored.
pub fn insert(list: &mut Vec<Arc<Report>>, report: Report) -> bool {
    let key = (report.obs_unix, report.kind);
    if let Some(existing) = list.iter_mut().find(|r| (r.obs_unix, r.kind) == key) {
        if report.cor && existing.raw != report.raw {
            *existing = Arc::new(report);
            return true;
        }
        return false;
    }
    let at = list.partition_point(|r| r.obs_unix <= report.obs_unix);
    list.insert(at, Arc::new(report));
    if list.len() > MAX_REPORTS_PER_STATION {
        list.remove(0);
    }
    true
}

/// Drop every report at or before `cutoff_unix`. Returns whether any went.
pub fn evict(reports: &mut BTreeMap<StationId, Vec<Arc<Report>>>, cutoff_unix: i64) -> bool {
    let mut changed = false;
    reports.retain(|_, list| {
        let before = list.len();
        list.retain(|r| r.obs_unix > cutoff_unix);
        changed |= list.len() != before;
        !list.is_empty()
    });
    changed
}

/// ADR-0035 §6's selection rule: the latest report with `obs_unix ≤ t` and
/// `t − obs_unix ≤ 90 min`, else nothing. `t` is the wall clock when live
/// and the displayed volume's start time otherwise.
pub fn current_at(list: &[Arc<Report>], t: i64) -> Option<&Arc<Report>> {
    let idx = list.partition_point(|r| r.obs_unix <= t);
    let r = list.get(idx.checked_sub(1)?)?;
    (t - r.obs_unix <= MAX_REPORT_AGE_SECS).then_some(r)
}

/// One change from the obs task, applied by `AppState::apply_obs`.
#[derive(Debug)]
pub enum ObsUpdate {
    /// The task started: the placed stations and the table's F1 counts.
    Stations { stations: Arc<[PlacedStation]>, info: ObsInfo },
    /// One poll's decoded reports, and its decode summary. Reports at or
    /// before `evict_before_unix` are dropped (ADR-0035 §6 retention).
    Reports {
        reports: Vec<Report>,
        undecodable: usize,
        undecodable_sample: Option<String>,
        skipped_tokens: usize,
        evict_before_unix: i64,
        at: Instant,
    },
    /// A poll whose bodies were identical to the previous poll's: only
    /// `last_success` moves (ADR-0035 §6).
    Unchanged { at: Instant },
    Failed { reason: String },
}

/// Apply one update. Returns whether `revision` was bumped. Reports from a
/// station that is not placed are dropped: the table decides what is shown
/// (ADR-0035 §4), whatever the server sends back.
pub fn apply(state: &mut ObsState, update: ObsUpdate) -> bool {
    let changed = match update {
        ObsUpdate::Stations { stations, info } => {
            let keep: std::collections::BTreeSet<StationId> = stations.iter().map(|s| s.id).collect();
            state.reports.retain(|id, _| keep.contains(id));
            state.stations = stations;
            state.info = ObsInfo { undecodable: state.info.undecodable, undecodable_sample: state.info.undecodable_sample.take(), ..info };
            state.enabled = true;
            true
        }
        ObsUpdate::Reports { reports, undecodable, undecodable_sample, skipped_tokens, evict_before_unix, at } => {
            let placed: std::collections::BTreeSet<StationId> = state.stations.iter().map(|s| s.id).collect();
            let mut changed = false;
            for report in reports {
                if report.obs_unix <= evict_before_unix || !placed.contains(&report.station) {
                    continue;
                }
                changed |= insert(state.reports.entry(report.station).or_default(), report);
            }
            changed |= evict(&mut state.reports, evict_before_unix);
            state.info.undecodable = undecodable;
            state.info.undecodable_sample = undecodable_sample;
            state.info.skipped_tokens = skipped_tokens;
            succeed(state, at);
            changed
        }
        ObsUpdate::Unchanged { at } => {
            succeed(state, at);
            false
        }
        ObsUpdate::Failed { reason } => {
            state.last_error = Some(reason);
            state.consecutive_failures = state.consecutive_failures.saturating_add(1);
            false
        }
    };
    if changed {
        state.revision += 1;
    }
    changed
}

fn succeed(state: &mut ObsState, at: Instant) {
    state.last_success = Some(at);
    state.last_error = None;
    state.consecutive_failures = 0;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::obs::metar::decode;

    const NOW: i64 = 1_795_829_400; // 2026-11-28 01:30Z

    fn report(line: &str) -> Report {
        decode(line, NOW).unwrap()
    }

    fn times(list: &[Arc<Report>]) -> Vec<i64> {
        list.iter().map(|r| r.obs_unix).collect()
    }

    #[test]
    fn insert_keeps_order_and_dedupes_by_time_and_kind() {
        let mut list = Vec::new();
        assert!(insert(&mut list, report("METAR KDOV 280055Z 23011KT")));
        assert!(insert(&mut list, report("METAR KDOV 272355Z 22013KT")));
        assert!(insert(&mut list, report("SPECI KDOV 280055Z 23011KT")), "a SPECI at the same minute is distinct");
        assert!(!insert(&mut list, report("METAR KDOV 280055Z 23011KT")), "an identical repeat changes nothing");
        assert!(!insert(&mut list, report("METAR KDOV 280055Z 99999KT")), "only a COR replaces");
        assert_eq!(list.len(), 3);
        assert!(times(&list).windows(2).all(|w| w[0] <= w[1]));
    }

    #[test]
    fn a_cor_replaces_the_report_it_corrects() {
        let mut list = Vec::new();
        insert(&mut list, report("METAR KDOV 280055Z 23011KT 08/02"));
        assert!(insert(&mut list, report("METAR COR KDOV 280055Z 23011KT 09/02")));
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].temp_c, Some(9.0));
    }

    #[test]
    fn the_per_station_bound_evicts_the_oldest() {
        let mut list = Vec::new();
        for m in 0..(MAX_REPORTS_PER_STATION + 3) {
            let (h, mi) = (m / 60, m % 60);
            insert(&mut list, report(&format!("SPECI KDOV 27{:02}{:02}Z 23011KT", 20 + h, mi)));
        }
        assert_eq!(list.len(), MAX_REPORTS_PER_STATION);
        assert_eq!(list[0].obs_unix, report("SPECI KDOV 272003Z").obs_unix);
    }

    #[test]
    fn evict_drops_old_reports_and_empty_stations() {
        let mut reports = BTreeMap::new();
        let mut a = Vec::new();
        insert(&mut a, report("METAR KDOV 272355Z"));
        insert(&mut a, report("METAR KDOV 280055Z"));
        reports.insert(a[0].station, a);
        let mut b = Vec::new();
        insert(&mut b, report("METAR KILG 272351Z"));
        reports.insert(b[0].station, b);
        let cutoff = report("METAR KDOV 280000Z").obs_unix;
        assert!(evict(&mut reports, cutoff));
        assert_eq!(reports.len(), 1);
        assert!(!evict(&mut reports, cutoff), "nothing left to evict");
    }

    #[test]
    fn current_at_respects_the_ninety_minute_edge_on_both_sides() {
        let mut list = Vec::new();
        insert(&mut list, report("METAR KDOV 280000Z"));
        let t0 = list[0].obs_unix;
        assert!(current_at(&list, t0).is_some(), "at the report's own time");
        assert!(current_at(&list, t0 + MAX_REPORT_AGE_SECS).is_some(), "exactly 90 min");
        assert!(current_at(&list, t0 + MAX_REPORT_AGE_SECS + 1).is_none(), "past 90 min");
        assert!(current_at(&list, t0 - 1).is_none(), "a report from the future is never shown");
    }

    #[test]
    fn current_at_picks_the_report_current_at_the_displayed_time() {
        let mut list = Vec::new();
        insert(&mut list, report("METAR KDOV 272355Z"));
        insert(&mut list, report("SPECI KDOV 280020Z"));
        insert(&mut list, report("METAR KDOV 280055Z"));
        let live = current_at(&list, NOW).unwrap();
        assert_eq!(live.obs_unix, report("METAR KDOV 280055Z").obs_unix, "Live: the newest");
        let paused = current_at(&list, report("METAR KDOV 280030Z").obs_unix).unwrap();
        assert_eq!(paused.kind, crate::obs::ReportKind::Speci, "At: the report current then");
    }

    fn placed(id: &str) -> PlacedStation {
        PlacedStation {
            id: StationId::parse(id).unwrap(),
            name: Arc::from(""),
            rank: 1,
            world: [0.0, 0.0],
            range_m: 0.0,
            north_rad: 0.0,
        }
    }

    fn with_stations() -> ObsState {
        let mut state = ObsState::default();
        apply(&mut state, ObsUpdate::Stations { stations: vec![placed("KDOV")].into(), info: ObsInfo::default() });
        state
    }

    fn reports(lines: &[&str], evict_before_unix: i64) -> ObsUpdate {
        ObsUpdate::Reports {
            reports: lines.iter().map(|l| report(l)).collect(),
            undecodable: 0,
            undecodable_sample: None,
            skipped_tokens: 0,
            evict_before_unix,
            at: Instant::now(),
        }
    }

    #[test]
    fn apply_keeps_only_placed_stations_and_bumps_revision_on_change() {
        let mut state = with_stations();
        let r0 = state.revision;
        assert!(apply(&mut state, reports(&["METAR KDOV 280055Z", "METAR KZZZ 280055Z"], 0)));
        assert_eq!(state.revision, r0 + 1);
        assert_eq!(state.reports.len(), 1, "KZZZ is not placed");
        assert!(!apply(&mut state, reports(&["METAR KDOV 280055Z"], 0)), "same reports again: no change");
        assert_eq!(state.revision, r0 + 1);
        assert!(!apply(&mut state, ObsUpdate::Unchanged { at: Instant::now() }));
    }

    #[test]
    fn a_failure_keeps_the_reports_and_a_success_clears_it() {
        let mut state = with_stations();
        apply(&mut state, reports(&["METAR KDOV 280055Z"], 0));
        let revision = state.revision;
        assert!(!apply(&mut state, ObsUpdate::Failed { reason: "HTTP error status: 503".into() }));
        assert!(!apply(&mut state, ObsUpdate::Failed { reason: "HTTP error status: 503".into() }));
        assert_eq!(state.reports.len(), 1, "the last good reports stay displayed (FR-SO-5)");
        assert_eq!((state.consecutive_failures, state.revision), (2, revision));
        assert!(state.last_error.is_some());
        apply(&mut state, ObsUpdate::Unchanged { at: Instant::now() });
        assert_eq!((state.consecutive_failures, state.last_error.as_deref()), (0, None));
    }

    #[test]
    fn apply_evicts_past_the_retention_cutoff() {
        let mut state = with_stations();
        apply(&mut state, reports(&["METAR KDOV 272355Z", "METAR KDOV 280055Z"], 0));
        let cutoff = report("METAR KDOV 280000Z").obs_unix;
        assert!(apply(&mut state, reports(&[], cutoff)));
        assert_eq!(times(&state.reports[&StationId::parse("KDOV").unwrap()]), vec![report("METAR KDOV 280055Z").obs_unix]);
    }

    #[test]
    fn selection_is_deterministic() {
        let mut a = Vec::new();
        let mut b = Vec::new();
        for line in ["METAR KDOV 272355Z", "SPECI KDOV 280020Z", "METAR KDOV 280055Z"] {
            insert(&mut a, report(line));
        }
        for line in ["METAR KDOV 280055Z", "METAR KDOV 272355Z", "SPECI KDOV 280020Z"] {
            insert(&mut b, report(line));
        }
        assert_eq!(a, b, "insertion order does not matter");
        assert_eq!(current_at(&a, NOW), current_at(&b, NOW));
    }
}
