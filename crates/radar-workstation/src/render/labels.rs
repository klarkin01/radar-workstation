//! City and radar-site label placement, and station-plot placement (stage-5-map-underlays.md S5-W6 §9,
//! ADR-0028 §5 as amended by stage-5-map-underlays.md §3.7; ADR-0035 §7): a greedy,
//! priority-ordered, screen-space collision cull over sized boxes. Pure — no
//! egui types, no window — unit-tested the same way [`super::view`] and
//! [`super::input`] are.
//!
//! **One pass for every source (stage-5-map-underlays.md S5-g; ADR-0035 §7).** Radar site ICAO identifiers,
//! station plots and city names are all egui drawing at `Order::Background`,
//! competing for the same screen space; separate passes would let a city name
//! land on a site identifier or a plot. So the caller hands [`select`] one
//! candidate slice in priority order — site labels first, then station plots
//! by table rank and distance, then cities — and this function trusts that
//! ordering rather than re-deriving it. Observations are data, and in this
//! instrument data beats place names. With the obs layer hidden the slice is
//! exactly the Stage 5 one.
//!
//! **Brute-force greedy, not a uniform grid (stage-5-map-underlays.md S5-h).** The pass is
//! self-limiting at a few hundred *placed* labels regardless of source
//! density — collision testing is candidate-against-placed, not
//! candidate-against-candidate — so a spatial index buys nothing at this
//! scale (ADR-0028 Measurement 4).

use super::view::{self, ViewState, Viewport};

/// ADR-0028 Measurement 4's box approximation: a magnitude, not a final
/// layout constant. `CHAR_W` is an average glyph advance at the proportional
/// font size `render::ui` draws labels with.
pub const CHAR_W: f32 = 6.6;
pub const LINE_H: f32 = 14.0;
pub const PAD: f32 = 3.0;

/// What a placed box is, for the painter: a text label (site identifier or
/// city name) or a station plot, by its index in the frame's selected-plot
/// list (ADR-0035 §7).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LabelKey {
    Text(&'static str),
    Station(u32),
}

/// One box a caller wants placed, anchored at a world point (metres). The
/// box is `size` pixels, its top-left at `screen + offset`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LabelCandidate {
    pub world: [f32; 2],
    pub key: LabelKey,
    offset: (f32, f32),
    size: (f32, f32),
}

impl LabelCandidate {
    /// A text label, anchored left-bottom at `screen + (5, -3)` (stage-5-map-underlays.md §9.1) —
    /// the anchor `render::ui::city_labels` draws at.
    pub fn text(world: [f32; 2], text: &'static str) -> Self {
        let w = CHAR_W * text.chars().count() as f32 + 2.0 * PAD;
        let h = LINE_H + 2.0 * PAD;
        Self { world, key: LabelKey::Text(text), offset: (5.0, -3.0 - h), size: (w, h) }
    }

    /// A station plot's fixed box (ADR-0035 §7), `offset`/`size` from
    /// `render::obs::PLOT_BOX`.
    pub fn plot(world: [f32; 2], index: u32, offset: (f32, f32), size: (f32, f32)) -> Self {
        Self { world, key: LabelKey::Station(index), offset, size }
    }
}

/// A box that survived placement, in screen pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PlacedLabel {
    pub screen: (f32, f32),
    pub key: LabelKey,
}

#[derive(Debug, Clone, Copy)]
struct ScreenBox {
    min: (f32, f32),
    max: (f32, f32),
}

fn candidate_box(screen: (f32, f32), c: &LabelCandidate) -> ScreenBox {
    let min = (screen.0 + c.offset.0, screen.1 + c.offset.1);
    ScreenBox { min, max: (min.0 + c.size.0, min.1 + c.size.1) }
}

fn overlaps(a: &ScreenBox, b: &ScreenBox) -> bool {
    a.min.0 < b.max.0 && a.max.0 > b.min.0 && a.min.1 < b.max.1 && a.max.1 > b.min.1
}

fn within(b: &ScreenBox, avail: [f32; 4]) -> bool {
    b.min.0 >= avail[0] && b.min.1 >= avail[1] && b.max.0 <= avail[2] && b.max.1 <= avail[3]
}

/// Greedy, priority-ordered, screen-space collision cull. `avail` is the
/// chrome-free rectangle `(min_x, min_y, max_x, max_y)` in physical pixels.
/// `candidates` must already be in priority order — site labels, then
/// station plots by table rank and distance, then cities in bundle order
/// (ADR-0035 §7); this function does not re-sort. A candidate is culled against
/// `avail` *before* placement — a label that would sit under the status bar
/// or the legend is never placed, rather than placed and then hidden — then
/// rejected if it overlaps any already-placed box; otherwise it is placed.
pub fn select(candidates: &[LabelCandidate], view: &ViewState, viewport: Viewport, avail: [f32; 4]) -> Vec<PlacedLabel> {
    let mut placed_boxes: Vec<ScreenBox> = Vec::new();
    let mut out = Vec::new();
    for c in candidates {
        let screen = view::world_to_screen((c.world[0] as f64, c.world[1] as f64), view, viewport);
        let candidate = candidate_box(screen, c);
        if !within(&candidate, avail) {
            continue;
        }
        if placed_boxes.iter().any(|p| overlaps(p, &candidate)) {
            continue;
        }
        placed_boxes.push(candidate);
        out.push(PlacedLabel { screen, key: c.key });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use radar_workstation::compute::DisplayProduct;

    const VP: Viewport = (1280.0, 800.0);
    const AVAIL: [f32; 4] = [0.0, 0.0, 1280.0, 780.0]; // status bar takes the bottom 20px

    fn view() -> ViewState {
        ViewState::initial(VP, DisplayProduct::Reflectivity, crate::render::timeline::Timeline::from_config(&Default::default()))
    }

    #[test]
    fn two_colliding_candidates_place_only_the_higher_rank() {
        let v = view();
        // Both project to (near) the same screen point.
        let candidates = [
            LabelCandidate::text([0.0, 0.0], "HIGH"),
            LabelCandidate::text([1.0, 0.0], "LOW"),
        ];
        let placed = select(&candidates, &v, VP, AVAIL);
        assert_eq!(placed.len(), 1, "{placed:?}");
        assert_eq!(placed[0].key, LabelKey::Text("HIGH"));
    }

    #[test]
    fn candidates_outside_the_available_rect_are_never_placed() {
        let v = view();
        // Far off in world space -> screen position outside VP entirely.
        let candidates = [LabelCandidate::text([10_000_000.0, 10_000_000.0], "OFF")];
        let placed = select(&candidates, &v, VP, AVAIL);
        assert!(placed.is_empty());
    }

    #[test]
    fn a_label_that_fits_beside_a_placed_one_is_placed() {
        let v = view();
        // Two well-separated world points -> non-overlapping screen boxes.
        let candidates = [
            LabelCandidate::text([0.0, 0.0], "A"),
            LabelCandidate::text([50_000.0, 0.0], "B"),
        ];
        let placed = select(&candidates, &v, VP, AVAIL);
        assert_eq!(placed.len(), 2, "{placed:?}");
    }

    #[test]
    fn dense_synthetic_input_self_limits() {
        // ADR-0028 §6: the shipped bundle (19 labels in a KDOX PPI) will
        // essentially never make the pass reject anything, so this is the
        // test that actually exercises rejection.
        let v = view();
        let mut candidates = Vec::new();
        for gx in 0..44 {
            for gy in 0..44 {
                // A grid far finer than one label's box, in world metres.
                let world = [(gx as f32 - 22.0) * 3_000.0, (gy as f32 - 22.0) * 3_000.0];
                candidates.push(LabelCandidate::text(world, "XXXXXX"));
            }
        }
        assert_eq!(candidates.len(), 1936, "44x44 grid, close enough to ADR-0028 §6's '~2,000 candidates'");
        let placed = select(&candidates, &v, VP, AVAIL);
        assert!(placed.len() < candidates.len(), "a dense grid must not all fit");
        assert!(!placed.is_empty(), "at least the first candidates should place");
        let probe = LabelCandidate::text([0.0, 0.0], "XXXXXX");
        for i in 0..placed.len() {
            for j in (i + 1)..placed.len() {
                let a = candidate_box(placed[i].screen, &probe);
                let b = candidate_box(placed[j].screen, &probe);
                assert!(!overlaps(&a, &b), "placed boxes {i} and {j} overlap: {a:?} vs {b:?}");
            }
        }
    }

    #[test]
    fn a_text_box_is_exactly_the_one_city_labels_reserved_before() {
        // The Stage 5 `candidate_box(screen, text)`, kept as the reference.
        let c = LabelCandidate::text([0.0, 0.0], "Dover");
        let b = candidate_box((100.0, 200.0), &c);
        let w = CHAR_W * 5.0 + 2.0 * PAD;
        let h = LINE_H + 2.0 * PAD;
        assert_eq!((b.min, b.max), ((105.0, 197.0 - h), (105.0 + w, 197.0)));
    }

    #[test]
    fn mixed_sizes_place_in_the_order_given_sites_then_plots_then_cities() {
        let v = view();
        // A site label, a station plot and a city, all at (nearly) one point.
        let candidates = [
            LabelCandidate::text([0.0, 0.0], "KDOX"),
            LabelCandidate::plot([0.0, 0.0], 0, (-40.0, -16.0), (70.0, 32.0)),
            LabelCandidate::text([0.0, 0.0], "Dover"),
            // A second plot clear of the first: placed.
            LabelCandidate::plot([60_000.0, 0.0], 1, (-40.0, -16.0), (70.0, 32.0)),
            // A city under the second plot: loses to it.
            LabelCandidate::text([60_000.0, 0.0], "Milford"),
        ];
        let placed: Vec<LabelKey> = select(&candidates, &v, VP, AVAIL).into_iter().map(|p| p.key).collect();
        assert_eq!(placed, [LabelKey::Text("KDOX"), LabelKey::Station(1)], "{placed:?}");
    }

    #[test]
    fn selection_is_deterministic() {
        let v = view();
        let candidates: Vec<LabelCandidate> = (0..50)
            .map(|i| LabelCandidate::text([i as f32 * 5_000.0, 0.0], "SITE"))
            .collect();
        let a = select(&candidates, &v, VP, AVAIL);
        let b = select(&candidates, &v, VP, AVAIL);
        assert_eq!(a, b);
    }
}
