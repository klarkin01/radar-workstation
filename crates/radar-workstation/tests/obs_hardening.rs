//! Hostile-input hardening for the surface-observation decoders
//! (design/surface-obs.md §4.4, Phase 4.3; BC-6, NFR-ST-2). The
//! `config_hardening.rs` pattern: a committed corpus run through plain
//! assertions, then the same corpus mutated by `fuzz-support`'s seeded
//! mutator, on stable `cargo test`.
//!
//! - METAR: every corpus line (real AWC reports, `fixtures/metar/`)
//!   decodes, a set of them to golden fields; mutations never panic and
//!   every D-14 bound holds; decode time stays under a generous ceiling.
//! - Station files: the station parser over mutations of the built-in
//!   table's own lines and the operator-file forms.

use std::time::{Duration, Instant};

use radar_workstation::obs::metar::{self, ReportKind, SkyCover};
use radar_workstation::obs::stations;

/// 2026-11-28 01:30Z — the corpus fetch time.
const NOW: i64 = 1_795_829_400;

fn fixture(name: &str) -> String {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/metar").join(name);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path:?}: {e}"))
}

fn corpus() -> Vec<String> {
    let mut lines: Vec<String> = fixture("corpus.txt").lines().map(str::to_string).collect();
    lines.extend(fixture("synthetic.txt").lines().map(str::to_string));
    lines
}

#[test]
fn every_corpus_line_decodes() {
    let lines = corpus();
    assert!(lines.len() >= 300, "{} lines", lines.len());
    for line in &lines {
        let r = metar::decode(line, NOW).unwrap_or_else(|e| panic!("{line:?}: {e}"));
        assert!(r.raw.len() <= metar::MAX_LINE_BYTES);
        assert!(r.weather.len() <= 3 && r.weather.iter().all(|w| w.len() <= 9));
        assert!(r.sky.len() <= 6);
        assert!(r.obs_unix <= NOW + metar::CLOCK_SKEW_SECS, "{line:?}");
        assert!(NOW - r.obs_unix < 32 * 86_400, "{line:?}: inside the archive's 30 days");
    }
}

#[test]
fn golden_fields_for_known_awkward_reports() {
    let decode = |line: &str| metar::decode(line, NOW).unwrap();

    let r = decode("METAR KDOV 280055Z AUTO 23011KT 10SM SCT075 08/02 A2959 RMK AO2 SLP024 T00830019");
    assert_eq!((r.station.as_str(), r.kind, r.auto), ("KDOV", ReportKind::Metar, true));
    assert_eq!(r.wind.map(|w| (w.dir_deg, w.speed_kt, w.gust_kt)), Some((Some(230), 11, None)));
    assert_eq!((r.vis_sm, r.total_cover(), r.temp_c, r.dew_c, r.slp_hpa), (Some(10.0), Some(SkyCover::Scattered), Some(8.3), Some(1.9), Some(1002.4)));

    let r = decode("METAR KILG 280051Z AUTO 23009KT 10SM OVC050 08/02 A2958 RMK AO2 SLP018 T00830017 PNO $");
    assert!(r.maintenance);
    assert_eq!(r.total_cover(), Some(SkyCover::Overcast));

    let nil = decode("METAR KDOV 280055Z NIL");
    assert!(nil.nil && nil.wind.is_none() && nil.temp_c.is_none());

    let p6 = decode("METAR KXYZ 280055Z AUTO 27015KT P6SM SKC 10/M02 A3001");
    assert_eq!((p6.vis_sm, p6.total_cover(), p6.dew_c), (Some(6.0), Some(SkyCover::Clear), Some(-2.0)));

    // Every corpus line with a given group decodes that group.
    for line in corpus() {
        let r = decode(&line);
        let body = line.split(" RMK ").next().unwrap_or(&line);
        let body = body.split([' ']).collect::<Vec<_>>();
        if body.contains(&"CAVOK") {
            assert_eq!(r.total_cover(), Some(SkyCover::Clear), "{line}");
            assert!(r.vis_sm.is_some(), "{line}");
        }
        if body.iter().any(|t| t.ends_with("MPS") && t.len() >= 7 && !t.starts_with("/")) {
            assert!(r.wind.is_some(), "MPS wind: {line}");
        }
        if body.iter().any(|t| t.starts_with("VV") && t.len() == 5) {
            assert_eq!(r.total_cover(), Some(SkyCover::Obscured), "{line}");
        }
        if body.iter().any(|t| t.ends_with("SM") && t.contains('/')) {
            let v = r.vis_sm.unwrap_or_else(|| panic!("fractional visibility: {line}"));
            assert!(v < 10.0, "{line}: {v}");
        }
        if line.starts_with("SPECI") {
            assert_eq!(r.kind, ReportKind::Speci);
        }
        if body.contains(&"COR") {
            assert!(r.cor, "{line}");
        }
    }
}

#[test]
fn mutated_metar_lines_never_panic_and_every_bound_holds() {
    let seeds: Vec<Vec<u8>> = corpus().into_iter().map(String::into_bytes).collect();
    let mut rng = fuzz_support::XorShift64::new(0x0B5E_57A7_10E5_EED5);
    for _ in 0..20_000 {
        let bytes = fuzz_support::mutate_one(&mut rng, &seeds);
        let text = String::from_utf8_lossy(&bytes);
        for line in text.lines() {
            if let Ok(r) = metar::decode(line, NOW) {
                assert!(r.raw.len() <= metar::MAX_LINE_BYTES);
                assert!(r.weather.len() <= 3);
                assert!(r.sky.len() <= 6);
                assert!(r.obs_unix <= NOW + metar::CLOCK_SKEW_SECS);
                assert!(r.temp_c.is_none_or(f32::is_finite) && r.slp_hpa.is_none_or(f32::is_finite));
                assert!(r.vis_sm.is_none_or(|v| v.is_finite() && v >= 0.0));
            }
        }
    }
}

#[test]
fn huge_and_hostile_lines_are_bounded() {
    for line in [
        "\0".repeat(100_000),
        format!("METAR KDOV 280055Z {}", "+TSRA ".repeat(100_000)),
        format!("METAR KDOV 280055Z {}", "9".repeat(1_000)),
        "METAR KDOV 999999Z".to_string(),
        "METAR KDOV 280055Z 99999G99999KT 99999/99999SM 999/999 A99999".to_string(),
        "METAR KDOV 280055Z 1 0/0SM 27015G15MPS".to_string(),
        "METAR KDOV 280055Z \u{1F32A}\u{FE0F} \u{0301}SM".to_string(),
    ] {
        let _ = metar::decode(&line, NOW);
    }
}

#[test]
fn decode_time_stays_under_a_generous_ceiling() {
    let lines = corpus();
    let start = Instant::now();
    for _ in 0..10 {
        for line in &lines {
            let _ = metar::decode(line, NOW);
        }
    }
    let per_line = start.elapsed() / (10 * lines.len() as u32);
    println!("metar::decode: {per_line:?} per line over {} corpus lines", lines.len());
    // One poll at the densest measured site is ~650 reports; even at 50 µs
    // each that is 33 ms of `spawn_blocking`, off the render loop.
    assert!(per_line < Duration::from_micros(50), "{per_line:?} per line");
}

#[test]
fn mutated_station_files_never_panic_and_every_bound_holds() {
    let seeds: Vec<Vec<u8>> = vec![
        include_str!("../src/obs/stations.txt").lines().take(400).collect::<Vec<_>>().join("\n").into_bytes(),
        b"replace-builtin\nKDOV 39.1295 -75.4660 1 DOVER AFB\n!KILG\n# comment\n".to_vec(),
        b"\xef\xbb\xbfKDOV\t39.1\t-75.4\t9\tTABS\r\n!K\nKDOV 91 0 1\n".to_vec(),
    ];
    let mut rng = fuzz_support::XorShift64::new(0x57A7_1015_F11E_5EED);
    for _ in 0..5_000 {
        let bytes = fuzz_support::mutate_one(&mut rng, &seeds);
        let (entries, report) = stations::parse(&String::from_utf8_lossy(&bytes));
        assert!(report.first_rejected.len() <= stations::REJECTED_SAMPLE);
        for entry in &entries {
            if let stations::Entry::Station(s) = entry {
                assert!(s.lat.is_finite() && (-90.0..=90.0).contains(&s.lat));
                assert!(s.lon.is_finite() && (-180.0..=180.0).contains(&s.lon));
                assert!(s.rank <= 9);
                assert!((3..=6).contains(&s.id.as_str().len()));
            }
        }
        let builtin = stations::parse("KAAA 1 1 1\n").0;
        let _ = stations::merge(&builtin, &entries);
    }
}
