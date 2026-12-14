//! Station plots (ADR-0035 §7, FR-SO-6): compositing layer 7,
//! drawn as egui shapes at `Order::Background` — the mechanism city labels
//! use — so there is no wgpu pipeline and no texture. Above the map lines
//! and range rings, below site markers' labels and city labels in the
//! shared declutter pass (ADR-0035 §7).
//!
//! [`plot_shapes`] is pure geometry, golden-tested without a window;
//! [`paint`] turns its output into egui shapes. The render loop only
//! selects ([`current_plots`]), lays out and paints — it never fetches,
//! decodes or projects (BC-7).
//!
//! ```text
//!         TT          PPP        TT  = temperature (upper left)
//!    WX     ◔─┬─┬              PPP = sea-level pressure, last 3 digits of tenths of hPa
//!         DD                     WX  = weather codes as text (+TSRA)
//!                                DD  = dewpoint (lower left)
//!                                ◔   = sky cover; the staff points toward where the wind comes from
//! ```
//!
//! **Barb side (ADR-0035 §7).** Northern Hemisphere convention: barbs and pennants
//! on the clockwise side of the staff, seen from the station looking out
//! along it — which is toward low pressure (Buys Ballot: back to the wind,
//! low pressure on the left; looking along the staff is facing the wind).
//! A west wind's staff points west and its barbs point north.

use std::sync::Arc;

use radar_workstation::config::TemperatureUnit;
use radar_workstation::obs::store::current_at;
use radar_workstation::obs::{ObsState, Report, SkyCover};

use super::labels::CHAR_W;

/// The sky circle's radius, px.
pub const CIRCLE_R: f32 = 4.0;
/// The calm ring's radius, px (a second, larger ring).
pub const CALM_R: f32 = 7.0;
/// Staff length from the circle's edge, px.
pub const STAFF_PX: f32 = 28.0;
/// A full barb's length; a half barb is half of it.
pub const BARB_PX: f32 = 12.0;
/// Distance along the staff between barbs.
pub const BARB_SPACING_PX: f32 = 4.0;
/// Gap between the circle and the text columns.
const TEXT_GAP: f32 = 7.0;
/// ADR-0035 §7's fixed declutter box: `(offset, size)` from the station point,
/// covering the circle, the text columns, and the inner part of the staff.
pub const PLOT_BOX: ((f32, f32), (f32, f32)) = ((-44.0, -16.0), (76.0, 32.0));
/// A gust is drawn only when it beats the sustained wind by this much.
const GUST_DRAW_MIN_KT: u16 = 10;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Align {
    RightBottom,
    RightTop,
    RightCenter,
    LeftBottom,
    Center,
}

/// One drawing primitive, in screen pixels (y down).
#[derive(Debug, Clone, PartialEq)]
pub enum PlotShape {
    Ring { center: (f32, f32), r: f32 },
    /// A filled sector of the sky circle, clockwise from screen-up.
    Sector { center: (f32, f32), r: f32, from_rad: f32, to_rad: f32 },
    Disc { center: (f32, f32), r: f32 },
    Segment { a: (f32, f32), b: (f32, f32) },
    Triangle { a: (f32, f32), b: (f32, f32), c: (f32, f32) },
    Text { pos: (f32, f32), align: Align, text: String },
}

fn add(p: (f32, f32), v: (f32, f32), k: f32) -> (f32, f32) {
    (p.0 + v.0 * k, p.1 + v.1 * k)
}

/// Unit vector `angle` radians clockwise from screen-up, in y-down screen
/// coordinates.
fn dir(angle: f32) -> (f32, f32) {
    (angle.sin(), -angle.cos())
}

pub fn format_temp(c: f32, unit: TemperatureUnit) -> String {
    let v = match unit {
        TemperatureUnit::Fahrenheit => c * 9.0 / 5.0 + 32.0,
        TemperatureUnit::Celsius => c,
    };
    format!("{:.0}", v.round())
}

/// Sea-level pressure as plotted: the last three digits of tenths of hPa
/// (1002.4 → `024`, 998.2 → `982`).
pub fn format_slp(hpa: f32) -> String {
    let tenths = (hpa * 10.0).round() as i64;
    format!("{:03}", tenths.rem_euclid(1000))
}

/// The barbs for `speed_kt`, rounded to the nearest 5 kt: (pennants, full
/// barbs, half barbs).
pub fn barb_counts(speed_kt: u16) -> (u16, u16, u16) {
    let rounded = (speed_kt + 2) / 5 * 5;
    (rounded / 50, rounded % 50 / 10, rounded % 10 / 5)
}

/// The station plot for `report` at screen point `c`. `north_rad` is local
/// true north at the station, clockwise from screen-up (ADR-0035 §7). A `NIL`
/// report draws nothing; one with neither wind nor sky draws only text.
pub fn plot_shapes(report: &Report, c: (f32, f32), north_rad: f32, unit: TemperatureUnit) -> Vec<PlotShape> {
    let mut out = Vec::new();
    if report.nil {
        return out;
    }
    let cover = report.total_cover();
    let calm = report.wind.is_some_and(|w| w.is_calm());

    if cover.is_some() || report.wind.is_some() {
        out.push(PlotShape::Ring { center: c, r: CIRCLE_R });
        match cover {
            None => out.push(PlotShape::Text { pos: c, align: Align::Center, text: "M".into() }),
            Some(SkyCover::Clear) => {}
            Some(SkyCover::Few) => out.push(sector(c, 0.25)),
            Some(SkyCover::Scattered) => out.push(sector(c, 0.5)),
            Some(SkyCover::Broken) => out.push(sector(c, 0.75)),
            Some(SkyCover::Overcast) => out.push(PlotShape::Disc { center: c, r: CIRCLE_R }),
            Some(SkyCover::Obscured) => {
                let k = CIRCLE_R * std::f32::consts::FRAC_1_SQRT_2;
                out.push(PlotShape::Segment { a: (c.0 - k, c.1 - k), b: (c.0 + k, c.1 + k) });
                out.push(PlotShape::Segment { a: (c.0 - k, c.1 + k), b: (c.0 + k, c.1 - k) });
            }
        }
        if calm {
            out.push(PlotShape::Ring { center: c, r: CALM_R });
        }
    }

    if let Some(wind) = report.wind.filter(|w| !w.is_calm()) {
        if let Some(from) = wind.dir_deg {
            let u = dir(north_rad + (from as f32).to_radians());
            // Clockwise perpendicular, in y-down coordinates.
            let v = (-u.1, u.0);
            let start = add(c, u, CIRCLE_R);
            let tip = add(c, u, CIRCLE_R + STAFF_PX);
            out.push(PlotShape::Segment { a: start, b: tip });

            let (pennants, fulls, halves) = barb_counts(wind.speed_kt);
            // Leaning outward: the barb's far end sits toward the tip.
            let lean = |p: (f32, f32), len: f32| add(add(p, u, len * 0.5), v, len * 0.866);
            let mut along = 0.0f32;
            for _ in 0..pennants {
                let p = add(tip, u, -along);
                let base = add(tip, u, -(along + BARB_SPACING_PX * 1.5));
                out.push(PlotShape::Triangle { a: p, b: base, c: add(base, v, BARB_PX) });
                along += BARB_SPACING_PX * 2.0;
            }
            for _ in 0..fulls {
                let p = add(tip, u, -along);
                out.push(PlotShape::Segment { a: p, b: lean(p, BARB_PX) });
                along += BARB_SPACING_PX;
            }
            if halves > 0 {
                // A lone half barb sits one spacing in from the tip, so it
                // is not read as a full barb (the station-model convention).
                if pennants == 0 && fulls == 0 {
                    along += BARB_SPACING_PX;
                }
                let p = add(tip, u, -along);
                out.push(PlotShape::Segment { a: p, b: lean(p, BARB_PX * 0.5) });
            }

            if let Some(gust) = wind.gust_kt.filter(|g| g.saturating_sub(wind.speed_kt) >= GUST_DRAW_MIN_KT) {
                out.push(PlotShape::Text { pos: add(tip, u, 8.0), align: Align::Center, text: format!("G{gust}") });
            }
        }
    }

    let left = c.0 - TEXT_GAP;
    let temp = report.temp_c.map(|t| format_temp(t, unit));
    let dew = report.dew_c.map(|d| format_temp(d, unit));
    let column_w = CHAR_W * temp.as_ref().map_or(0, String::len).max(dew.as_ref().map_or(0, String::len)) as f32;
    if let Some(t) = temp {
        out.push(PlotShape::Text { pos: (left, c.1 - 2.0), align: Align::RightBottom, text: t });
    }
    if let Some(d) = dew {
        out.push(PlotShape::Text { pos: (left, c.1 + 2.0), align: Align::RightTop, text: d });
    }
    if !report.weather.is_empty() {
        let pos = (left - column_w - 4.0, c.1);
        out.push(PlotShape::Text { pos, align: Align::RightCenter, text: report.weather.join(" ") });
    }
    if let Some(slp) = report.slp_hpa {
        out.push(PlotShape::Text { pos: (c.0 + TEXT_GAP, c.1 - 2.0), align: Align::LeftBottom, text: format_slp(slp) });
    }
    out
}

fn sector(c: (f32, f32), fraction: f32) -> PlotShape {
    PlotShape::Sector { center: c, r: CIRCLE_R, from_rad: 0.0, to_rad: fraction * std::f32::consts::TAU }
}

/// One station selected for this frame: its index in `ObsState::stations`
/// and the report current at the displayed time (ADR-0035 §6).
#[derive(Debug, Clone)]
pub struct CurrentPlot {
    pub station: usize,
    pub report: Arc<Report>,
}

/// Every placed station's report current at `t`, in the stations' priority
/// order, skipping stations with nothing to draw (no current report, or a
/// `NIL` one).
pub fn current_plots(obs: &ObsState, t: i64) -> Vec<CurrentPlot> {
    obs.stations
        .iter()
        .enumerate()
        .filter_map(|(i, s)| {
            let report = current_at(obs.reports.get(&s.id)?, t)?;
            (!report.nil).then(|| CurrentPlot { station: i, report: Arc::clone(report) })
        })
        .collect()
}

/// The plot under the cursor, if any is within `max_px` of it (ADR-0035 §7): the
/// nearest among the already-placed plots.
pub fn nearest_plot(placed: &[(u32, (f32, f32))], cursor: (f32, f32), max_px: f32) -> Option<u32> {
    placed
        .iter()
        .map(|&(i, p)| (i, (p.0 - cursor.0).hypot(p.1 - cursor.1)))
        .filter(|&(_, d)| d <= max_px)
        .min_by(|a, b| a.1.total_cmp(&b.1))
        .map(|(i, _)| i)
}

/// The station plot's colour (ADR-0035): light yellow, measured by the
/// ADR-0032 CIE76 ΔE method against every bundled palette entry — min ΔE
/// 26.1 (ZDR 1 dB), 102.8 over the background — drawn over a near-black
/// shadow like the city labels, which carries the contrast where ΔE alone
/// is weakest.
pub const PLOT_COLOR: egui::Color32 = egui::Color32::from_rgb(255, 236, 140);
const SHADOW: egui::Color32 = egui::Color32::from_rgba_premultiplied(0, 0, 0, 190);

/// Paint `shapes` with `painter`: each primitive twice, a shadow copy offset
/// by `(1, 1)` under the coloured one.
pub fn paint(painter: &egui::Painter, shapes: &[PlotShape], font: &egui::FontId) {
    for (offset, color) in [(egui::vec2(1.0, 1.0), SHADOW), (egui::Vec2::ZERO, PLOT_COLOR)] {
        let p = |q: (f32, f32)| egui::pos2(q.0, q.1) + offset;
        let stroke = egui::Stroke::new(1.3, color);
        for shape in shapes {
            match shape {
                PlotShape::Ring { center, r } => {
                    painter.circle_stroke(p(*center), *r, stroke);
                }
                PlotShape::Disc { center, r } => {
                    painter.circle_filled(p(*center), *r, color);
                }
                PlotShape::Sector { center, r, from_rad, to_rad } => {
                    const STEPS: usize = 12;
                    let mut points = vec![p(*center)];
                    for k in 0..=STEPS {
                        let a = from_rad + (to_rad - from_rad) * k as f32 / STEPS as f32;
                        let d = dir(a);
                        points.push(p((center.0 + d.0 * r, center.1 + d.1 * r)));
                    }
                    // A convex fan from the centre: a filled convex polygon.
                    painter.add(egui::Shape::convex_polygon(points, color, egui::Stroke::NONE));
                }
                PlotShape::Segment { a, b } => {
                    painter.line_segment([p(*a), p(*b)], stroke);
                }
                PlotShape::Triangle { a, b, c } => {
                    painter.add(egui::Shape::convex_polygon(vec![p(*a), p(*b), p(*c)], color, egui::Stroke::NONE));
                }
                PlotShape::Text { pos, align, text } => {
                    let align = match align {
                        Align::RightBottom => egui::Align2::RIGHT_BOTTOM,
                        Align::RightTop => egui::Align2::RIGHT_TOP,
                        Align::RightCenter => egui::Align2::RIGHT_CENTER,
                        Align::LeftBottom => egui::Align2::LEFT_BOTTOM,
                        Align::Center => egui::Align2::CENTER_CENTER,
                    };
                    painter.text(p(*pos), align, text, font.clone(), color);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use radar_workstation::obs::metar::decode;

    use super::*;

    const NOW: i64 = 1_795_829_400; // 2026-11-28 01:30Z
    const C: (f32, f32) = (100.0, 100.0);
    const F: TemperatureUnit = TemperatureUnit::Fahrenheit;

    fn shapes(groups: &str) -> Vec<PlotShape> {
        plot_shapes(&decode(&format!("METAR KDOV 280055Z {groups}"), NOW).unwrap(), C, 0.0, F)
    }

    fn segments(s: &[PlotShape]) -> Vec<((f32, f32), (f32, f32))> {
        s.iter().filter_map(|x| if let PlotShape::Segment { a, b } = x { Some((*a, *b)) } else { None }).collect()
    }

    fn close(a: (f32, f32), b: (f32, f32)) -> bool {
        (a.0 - b.0).abs() < 1e-3 && (a.1 - b.1).abs() < 1e-3
    }

    #[test]
    fn calm_is_a_second_larger_ring_and_no_staff() {
        let s = shapes("00000KT CLR");
        assert!(s.contains(&PlotShape::Ring { center: C, r: CIRCLE_R }));
        assert!(s.contains(&PlotShape::Ring { center: C, r: CALM_R }));
        assert!(segments(&s).is_empty());
    }

    #[test]
    fn barb_counts_round_to_the_nearest_five_knots() {
        assert_eq!(barb_counts(2), (0, 0, 0));
        assert_eq!(barb_counts(5), (0, 0, 1));
        assert_eq!(barb_counts(10), (0, 1, 0));
        assert_eq!(barb_counts(13), (0, 1, 1));
        assert_eq!(barb_counts(15), (0, 1, 1));
        assert_eq!(barb_counts(50), (1, 0, 0));
        assert_eq!(barb_counts(65), (1, 1, 1));
        assert_eq!(barb_counts(67), (1, 1, 1));
        assert_eq!(barb_counts(68), (1, 2, 0));
    }

    #[test]
    fn a_north_wind_staff_points_straight_up() {
        let s = shapes("36010KT CLR");
        let staff = segments(&s)[0];
        assert!(close(staff.0, (100.0, 100.0 - CIRCLE_R)));
        assert!(close(staff.1, (100.0, 100.0 - CIRCLE_R - STAFF_PX)));
    }

    #[test]
    fn a_west_wind_staff_points_west_and_its_barb_points_north() {
        let s = shapes("27010KT CLR");
        let segs = segments(&s);
        let (staff, barb) = (segs[0], segs[1]);
        assert!(staff.1 .0 < staff.0 .0 && (staff.1 .1 - staff.0 .1).abs() < 1e-3, "staff toward −x: {staff:?}");
        assert!(barb.1 .1 < barb.0 .1, "the barb leans north (screen-up) — Northern Hemisphere: {barb:?}");
        assert!(barb.1 .0 < barb.0 .0, "and outward, toward the tip");
    }

    #[test]
    fn five_ten_fifteen_fifty_and_sixty_five_knots() {
        let count = |s: &[PlotShape]| {
            let tris = s.iter().filter(|x| matches!(x, PlotShape::Triangle { .. })).count();
            (tris, segments(s).len() - 1)
        };
        assert_eq!(count(&shapes("36005KT CLR")), (0, 1), "one half barb");
        assert_eq!(count(&shapes("36010KT CLR")), (0, 1), "one full barb");
        assert_eq!(count(&shapes("36015KT CLR")), (0, 2), "full + half");
        assert_eq!(count(&shapes("36050KT CLR")), (1, 0), "one pennant");
        assert_eq!(count(&shapes("36065KT CLR")), (1, 2), "pennant + full + half");
    }

    #[test]
    fn a_lone_half_barb_sits_one_spacing_in_from_the_tip() {
        let segs = segments(&shapes("36005KT CLR"));
        let tip = segs[0].1;
        assert!(close(segs[1].0, (tip.0, tip.1 + BARB_SPACING_PX)), "{:?}", segs[1]);
        let full = segments(&shapes("36010KT CLR"));
        assert!(close(full[1].0, full[0].1), "a full barb starts at the tip");
    }

    #[test]
    fn variable_wind_draws_no_staff() {
        let s = shapes("VRB03KT CLR");
        assert!(segments(&s).is_empty());
        assert!(s.contains(&PlotShape::Ring { center: C, r: CIRCLE_R }));
    }

    #[test]
    fn every_sky_cover() {
        let sector = |s: &[PlotShape]| {
            s.iter().find_map(|x| if let PlotShape::Sector { to_rad, .. } = x { Some(*to_rad) } else { None })
        };
        use std::f32::consts::TAU;
        assert_eq!(sector(&shapes("FEW020")), Some(0.25 * TAU));
        assert_eq!(sector(&shapes("SCT020")), Some(0.5 * TAU));
        assert_eq!(sector(&shapes("BKN020")), Some(0.75 * TAU));
        assert!(shapes("OVC020").contains(&PlotShape::Disc { center: C, r: CIRCLE_R }));
        for clear in ["CLR", "SKC", "NSC", "NCD"] {
            let s = shapes(clear);
            assert_eq!(s, vec![PlotShape::Ring { center: C, r: CIRCLE_R }], "{clear}: an empty circle");
        }
        assert_eq!(segments(&shapes("VV002")).len(), 2, "obscured: ⊗");
        let missing = shapes("36010KT");
        assert!(missing.iter().any(|x| matches!(x, PlotShape::Text { text, .. } if text == "M")), "wind but no sky: M");
    }

    #[test]
    fn a_gust_is_drawn_only_ten_knots_over_the_sustained_wind() {
        let gust = |g: &str| shapes(g).into_iter().any(|x| matches!(x, PlotShape::Text { text, .. } if text.starts_with('G')));
        assert!(gust("36015G25KT CLR"));
        assert!(!gust("36015G24KT CLR"));
    }

    #[test]
    fn the_barb_is_rotated_by_local_north() {
        let r = decode("METAR KDOV 280055Z 36010KT CLR", NOW).unwrap();
        let tilted = plot_shapes(&r, C, 0.1, F);
        let staff = segments(&tilted)[0];
        let angle = (staff.1 .0 - staff.0 .0).atan2(-(staff.1 .1 - staff.0 .1));
        assert!((angle - 0.1).abs() < 1e-4, "a north wind at a station whose north is tilted 0.1 rad: {angle}");
    }

    #[test]
    fn text_fields_and_units() {
        let s = shapes("36010KT -TSRA BKN020 23/18 A2992 RMK SLP132 T02330183");
        let texts: Vec<&str> = s.iter().filter_map(|x| if let PlotShape::Text { text, .. } = x { Some(text.as_str()) } else { None }).collect();
        assert_eq!(texts, ["74", "65", "-TSRA", "132"]);
        let c = plot_shapes(&decode("METAR KDOV 280055Z 23/18", NOW).unwrap(), C, 0.0, TemperatureUnit::Celsius);
        assert!(c.contains(&PlotShape::Text { pos: (93.0, 98.0), align: Align::RightBottom, text: "23".into() }));
        assert_eq!(format_slp(998.2), "982");
        assert_eq!(format_slp(1002.4), "024");
    }

    #[test]
    fn nil_draws_nothing_and_text_only_reports_draw_only_text() {
        assert!(shapes("NIL").is_empty());
        let s = shapes("23/18");
        assert!(s.iter().all(|x| matches!(x, PlotShape::Text { .. })), "{s:?}");
    }

    #[test]
    fn the_nearest_plot_within_twelve_pixels_and_none_beyond() {
        let placed = [(0, (100.0, 100.0)), (1, (110.0, 100.0))];
        assert_eq!(nearest_plot(&placed, (108.0, 101.0), 12.0), Some(1));
        assert_eq!(nearest_plot(&placed, (100.0, 112.0), 12.0), Some(0));
        assert_eq!(nearest_plot(&placed, (100.0, 112.5), 12.0), None);
        assert_eq!(nearest_plot(&[], (0.0, 0.0), 12.0), None);
    }
}
