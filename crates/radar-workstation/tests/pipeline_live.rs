//! Live end-to-end test through the full wiring (stage-2-make-the-application-exist.md S2-W2 §4.5): `main.rs`'s
//! actual production path — `Pipeline::spawn` — against a real site,
//! asserting `AppState` becomes non-empty within a generous deadline and
//! printing the wall-clock time to first visible sweep. `#[ignore]`d —
//! dials out to a real bucket. Run with:
//!
//!   cargo test -p radar-workstation --test pipeline_live -- --ignored --nocapture
//!
//! `tests/assembly_live.rs` already measures the poller+assembler pair in
//! isolation (1.5s, per stage-0-1's Results). This measures the same thing
//! through the full `Pipeline`/`AppState` wiring this plan adds — a direct
//! comparison against that earlier, narrower figure.

use std::sync::Arc;
use std::time::{Duration, Instant};

use radar_workstation::compute::DisplayProduct;
use radar_workstation::ingest::s3_poll::IngestStatus;
use radar_workstation::pipeline::Pipeline;
use radar_workstation::sites;
use radar_workstation::state::{AppState, RetentionPolicy};

const LIVE_TEST_SITE: &str = "KDOX";
const DEADLINE: Duration = Duration::from_secs(60);
const POLL_INTERVAL: Duration = Duration::from_millis(100);

/// Polls `f` every `POLL_INTERVAL` until it returns `Some`, or `DEADLINE`
/// passes.
fn poll_until<T>(mut f: impl FnMut() -> Option<T>) -> Option<T> {
    let start = Instant::now();
    while start.elapsed() < DEADLINE {
        if let Some(v) = f() {
            return Some(v);
        }
        std::thread::sleep(POLL_INTERVAL);
    }
    None
}

#[test]
#[ignore]
fn pipeline_spawn_produces_a_visible_sweep_within_the_deadline() {
    let site = sites::by_id(LIVE_TEST_SITE).expect("site in bundled table");
    let (status, status_reader) = radar_workstation::rt::watch(IngestStatus::default());
    let state = Arc::new(AppState::new(site, status_reader, RetentionPolicy::default()));

    let start = Instant::now();
    let pipeline = Pipeline::spawn(
        site,
        Arc::clone(&state),
        status,
        radar_workstation::ingest::s3_poll::DEFAULT_POLL_INTERVAL,
        0,
    )
    .expect("pipeline threads");

    let result = poll_until(|| Some(state.snapshot()).filter(|snapshot| !snapshot.sweeps.is_empty()));

    let elapsed = start.elapsed();
    pipeline.shutdown();

    let snapshot = result.expect("no sweep became visible in AppState within the deadline");
    println!(
        "pipeline_spawn_produces_a_visible_sweep_within_the_deadline: time_to_first_sweep={elapsed:?} \
         sweeps={} ingest_state={:?}",
        snapshot.sweeps.len(),
        snapshot.ingest.state,
    );
}

/// stage-3-compute-layer.md S3-W5 §8.2: the same live pipeline, now asserting the *compute* stage's
/// contract — a gridded reflectivity product, not just a sweep — and that
/// gridding never starves the poller (`IngestStatus::state` must stay
/// `Polling`, never `Stalled`/`Retrying`, across the whole run). Wall-clock
/// to the first gridded sweep is printed for direct comparison against
/// Stage 2's measured 3.565s to the first *applied* (ungridded) sweep.
#[test]
#[ignore]
fn pipeline_spawn_produces_a_gridded_reflectivity_sweep_without_starving_the_poller() {
    use radar_workstation::ingest::s3_poll::IngestState;

    let site = sites::by_id(LIVE_TEST_SITE).expect("site in bundled table");
    let (status, status_reader) = radar_workstation::rt::watch(IngestStatus::default());
    let state = Arc::new(AppState::new(site, status_reader.clone(), RetentionPolicy::default()));

    let start = Instant::now();
    let pipeline = Pipeline::spawn(
        site,
        Arc::clone(&state),
        status,
        radar_workstation::ingest::s3_poll::DEFAULT_POLL_INTERVAL,
        0,
    )
    .expect("pipeline threads");

    // Sample ingest health on every poll while waiting for the first grid —
    // sampling only at the end would miss a transient stall compute
    // introduced and then recovered from.
    let mut observed_non_polling = None;
    let result = poll_until(|| {
        let ingest_state = status_reader.get().state;
        if ingest_state != IngestState::Polling && observed_non_polling.is_none() {
            observed_non_polling = Some(ingest_state);
        }
        let snapshot = state.snapshot();
        let gridded = snapshot.sweeps.iter().any(|s| s.grids.iter().any(|g| g.product == DisplayProduct::Reflectivity));
        gridded.then_some(snapshot)
    });

    let elapsed = start.elapsed();
    pipeline.shutdown();

    let snapshot = result.expect("no gridded reflectivity sweep became visible within the deadline");
    println!(
        "pipeline_spawn_produces_a_gridded_reflectivity_sweep_without_starving_the_poller: \
         time_to_first_gridded_sweep={elapsed:?} sweeps={} ingest_state={:?}",
        snapshot.sweeps.len(),
        snapshot.ingest.state,
    );
    assert!(
        observed_non_polling.is_none(),
        "ingest state left Polling at least once ({observed_non_polling:?}) — compute may have starved the poller"
    );
}
