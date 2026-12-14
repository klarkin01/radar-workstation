//! Surface observations from METAR (Stage 6 as revised,
//! ADR-0035). Library-side so the decoder, the
//! station table and the store are tested without the render crate (the
//! `time.rs` precedent); `render::obs` draws them.
//!
//! The data flow is one-way, like the radar path: the station table is
//! parsed and placed once at task start ([`stations`], [`place`]), the
//! supervised poll task ([`task`]) fetches raw text from the one fixed AWC
//! host and decodes it ([`metar`]), `AppState::apply_obs` stores it
//! ([`store`]), and the render loop only selects and paints.

pub mod metar;
pub mod stations;
pub mod store;
pub mod task;

use std::sync::Arc;

use crate::compute::geometry::az_eq_project;
use crate::sites::Site;

pub use metar::{Report, ReportKind, SkyCover, Wind};
pub use store::{ObsInfo, ObsState, ObsUpdate};

/// A METAR station identifier: 3–6 characters of `[A-Z0-9]`, upper-cased
/// on parse. `Copy` and fixed-size so it costs nothing to key on.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct StationId {
    bytes: [u8; 6],
    len: u8,
}

impl StationId {
    pub const MIN_LEN: usize = 3;
    pub const MAX_LEN: usize = 6;

    /// `None` unless `s` is 3–6 ASCII letters or digits (either case).
    pub fn parse(s: &str) -> Option<Self> {
        let b = s.as_bytes();
        if !(Self::MIN_LEN..=Self::MAX_LEN).contains(&b.len()) || !b.iter().all(u8::is_ascii_alphanumeric) {
            return None;
        }
        let mut bytes = [0u8; 6];
        for (dst, src) in bytes.iter_mut().zip(b) {
            *dst = src.to_ascii_uppercase();
        }
        Some(Self { bytes, len: b.len() as u8 })
    }

    pub fn as_str(&self) -> &str {
        // Constructed only from ASCII alphanumerics.
        std::str::from_utf8(&self.bytes[..self.len as usize]).unwrap_or("")
    }
}

impl std::fmt::Display for StationId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::fmt::Debug for StationId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "StationId({})", self.as_str())
    }
}

/// One row of the merged station table (ADR-0035 §4).
#[derive(Debug, Clone, PartialEq)]
pub struct Station {
    pub id: StationId,
    pub lat: f64,
    pub lon: f64,
    /// 0–9, lower is more important: the declutter priority (ADR-0035 §7).
    pub rank: u8,
    pub name: Arc<str>,
}

/// A station placed in the active site's azimuthal equidistant frame, once
/// per site load, off the render loop (ADR-0035 §6, §7).
#[derive(Debug, Clone, PartialEq)]
pub struct PlacedStation {
    pub id: StationId,
    pub name: Arc<str>,
    pub rank: u8,
    /// Metres east / north of the site.
    pub world: [f32; 2],
    /// Distance from the site, metres.
    pub range_m: f32,
    /// Direction of true north *at the station*, clockwise from world +y
    /// (screen-up), in radians. Wind direction is relative to it (ADR-0035 §7).
    pub north_rad: f32,
}

/// The radar's own maximum range: stations further out are not requested
/// (ADR-0035 §5). A constant, not a key (Restraint).
pub const RANGE_M: f64 = 460_000.0;
/// Most stations kept in range; the furthest are dropped past it (ADR-0035 §8).
pub const MAX_STATIONS_IN_RANGE: usize = 2_000;

/// Metres per degree of latitude on the projection's sphere — for the
/// 1 km north offset `north_rad` is measured from.
const M_PER_DEG_LAT: f64 = 6_371_000.0 * std::f64::consts::PI / 180.0;

/// Local north at `(lat, lon)` in the site-centred frame: the direction
/// from the station's projected point toward a point 1 km north of it
/// (south of it, reversed, within 1 km of the pole).
fn north_rad(site: &Site, lat: f64, lon: f64, at: (f64, f64)) -> f32 {
    let dlat = 1_000.0 / M_PER_DEG_LAT;
    let (lat2, sign) = if lat + dlat <= 90.0 { (lat + dlat, 1.0) } else { (lat - dlat, -1.0) };
    let (x2, y2) = az_eq_project(site.lat, site.lon, lat2, lon);
    let (dx, dy) = ((x2 - at.0) * sign, (y2 - at.1) * sign);
    dx.atan2(dy) as f32
}

/// Every station of `table` within [`RANGE_M`] of `site`, placed, in
/// declutter priority order: rank, then distance, then id (deterministic).
/// Past [`MAX_STATIONS_IN_RANGE`] the furthest are dropped and the count
/// dropped is returned.
pub fn place<'a>(table: impl IntoIterator<Item = &'a Station>, site: &Site) -> (Vec<PlacedStation>, usize) {
    let mut placed: Vec<PlacedStation> = table
        .into_iter()
        .filter_map(|s| {
            let (x, y) = az_eq_project(site.lat, site.lon, s.lat, s.lon);
            let range = x.hypot(y);
            (range <= RANGE_M).then(|| PlacedStation {
                id: s.id,
                name: Arc::clone(&s.name),
                rank: s.rank,
                world: [x as f32, y as f32],
                range_m: range as f32,
                north_rad: north_rad(site, s.lat, s.lon, (x, y)),
            })
        })
        .collect();
    let mut dropped = 0;
    if placed.len() > MAX_STATIONS_IN_RANGE {
        placed.sort_by(|a, b| a.range_m.total_cmp(&b.range_m).then(a.id.cmp(&b.id)));
        dropped = placed.len() - MAX_STATIONS_IN_RANGE;
        placed.truncate(MAX_STATIONS_IN_RANGE);
    }
    placed.sort_by(|a, b| a.rank.cmp(&b.rank).then(a.range_m.total_cmp(&b.range_m)).then(a.id.cmp(&b.id)));
    (placed, dropped)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kdox() -> &'static Site {
        crate::sites::by_id("KDOX").unwrap()
    }

    fn station(id: &str, lat: f64, lon: f64, rank: u8) -> Station {
        Station { id: StationId::parse(id).unwrap(), lat, lon, rank, name: Arc::from("") }
    }

    #[test]
    fn station_ids_are_three_to_six_alphanumerics_upper_cased() {
        assert_eq!(StationId::parse("kdov").unwrap().as_str(), "KDOV");
        assert_eq!(StationId::parse("7A1").unwrap().as_str(), "7A1");
        assert_eq!(StationId::parse("ABCDEF").unwrap().as_str(), "ABCDEF");
        for bad in ["", "KD", "ABCDEFG", "KD V", "KD-V", "KDÖV", "K\u{0}DV"] {
            assert!(StationId::parse(bad).is_none(), "{bad:?}");
        }
    }

    #[test]
    fn a_station_due_north_has_north_straight_up() {
        let site = kdox();
        let (placed, _) = place([&station("NRTH", site.lat + 2.0, site.lon, 1)], site);
        assert!(placed[0].north_rad.abs() < 1e-4, "{}", placed[0].north_rad);
    }

    #[test]
    fn a_station_400_km_east_has_the_expected_meridian_convergence() {
        // On the sphere, the azimuthal equidistant frame's meridians converge
        // by about Δλ·sin(φ) at this range — the same first-order figure a
        // Lambert conformal chart's convergence angle uses. North tilts
        // *toward* the site's meridian, so for a station east of the site it
        // points left of screen-up: negative, clockwise-positive.
        let site = kdox();
        let dlon = 400_000.0 / (M_PER_DEG_LAT * site.lat.to_radians().cos());
        let (placed, _) = place([&station("EAST", site.lat, site.lon + dlon, 1)], site);
        let expected = -(dlon.to_radians() * site.lat.to_radians().sin());
        let got = placed[0].north_rad as f64;
        assert!((got - expected).abs() < 0.01, "expected ≈{expected:.4} rad, got {got:.4}");
        assert!(got < -0.03, "a visible rotation at this range, not ~0: {got}");
    }

    #[test]
    fn the_range_filter_holds_at_its_edge() {
        let site = kdox();
        let dlat_in = 459_900.0 / M_PER_DEG_LAT;
        let dlat_out = 460_100.0 / M_PER_DEG_LAT;
        let inside = station("INSIDE", site.lat + dlat_in, site.lon, 1);
        let outside = station("OUTSID", site.lat + dlat_out, site.lon, 1);
        let (placed, dropped) = place([&inside, &outside], site);
        let ids: Vec<&str> = placed.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids, ["INSIDE"]);
        assert_eq!(dropped, 0);
    }

    #[test]
    fn placement_is_in_rank_then_distance_order_and_capped() {
        let site = kdox();
        let near = station("NEAR", site.lat + 0.1, site.lon, 3);
        let far = station("FAR", site.lat + 1.0, site.lon, 3);
        let ranked = station("RANK", site.lat + 2.0, site.lon, 0);
        let (placed, _) = place([&near, &far, &ranked], site);
        let ids: Vec<&str> = placed.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids, ["RANK", "NEAR", "FAR"]);

        let many: Vec<Station> = (0..MAX_STATIONS_IN_RANGE + 5)
            .map(|i| station(&format!("S{i:04}"), site.lat + (i as f64) * 0.0005, site.lon, 5))
            .collect();
        let (placed, dropped) = place(&many, site);
        assert_eq!((placed.len(), dropped), (MAX_STATIONS_IN_RANGE, 5));
        assert!(placed.iter().all(|p| p.id.as_str() < "S2000"), "the furthest are the ones dropped");
    }
}
