//! Live validation of the surface-observation path against the real AWC
//! service (design/surface-obs.md L-1). `#[ignore]`d — not part of default
//! CI, and it opens a connection to aviationweather.gov. Run with:
//!
//!   cargo test -p radar-workstation --test obs_live -- --ignored
//!
//! One fetch for KDOX's stations through the production client, decoded and
//! placed exactly as the obs task does.

use std::time::{SystemTime, UNIX_EPOCH};

use radar_workstation::obs::{self, stations, task};

#[tokio::test]
#[ignore]
async fn one_real_fetch_for_kdox_decodes_and_places_reports() {
    let site = radar_workstation::sites::by_id("KDOX").unwrap();
    let (table, _, events) = stations::load(None);
    assert!(events.is_empty(), "{events:?}");
    let (placed, _) = obs::place(table.values(), site);
    assert!(placed.len() > 100, "{} stations in range", placed.len());

    let ids: Vec<&str> = placed.iter().take(task::BATCH).map(|s| s.id.as_str()).collect();
    let mut client = http_ingest::AwcClient::new();
    let body = client.metar(&ids, task::POLL_HOURS).await.expect("AWC answered");
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() as i64;
    let decoded = task::decode_all(&[body], now);

    assert!(!decoded.reports.is_empty(), "no reports decoded");
    assert_eq!(decoded.undecodable, 0, "sample: {:?}", decoded.sample);
    assert!(decoded.reports.len() < task::AWC_CAP, "one batch must stay under the cap");
    for r in &decoded.reports {
        assert!(placed.iter().any(|s| s.id == r.station), "{} was not requested", r.station);
        assert!((now - r.obs_unix).abs() < 2 * 3600, "{}: {}", r.station, r.raw);
    }
}
