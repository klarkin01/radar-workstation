//! The compute layer (Stage 3): turns closed sweeps into GPU-ready grids.
//! Sits between assembly and the applier — `poller → assembly → compute →
//! applier → AppState` — and produces exactly the bytes a texture will hold
//! plus the metadata a shader will need as uniforms. It draws nothing: no
//! wgpu, no window, no shader. That is Stage 4.
//!
//! [`DisplayProduct`] is distinct from `nexrad_decoder::ProductKind`: it
//! also covers products the decoder never sees (Echo Tops, VIL) and
//! excludes the moments Q8 deferred (PHI, CFP). [`grid::SweepGrid`] is a
//! single-channel 8-bit grid plus scale/offset (ADR-0020's R8 + LUT
//! representation) — see `grid.rs` for the gridding algorithm and
//! `palette.rs` for how a grid's cell values become colour.

pub mod cut;
pub mod derived;
pub mod geometry;
pub mod grid;
pub mod palette;

#[cfg(test)]
mod test_support;

use std::sync::Arc;

use nexrad_decoder::{ProductKind, VolumeStatus};

use crate::assembly::{AssemblyEvent, VolumeId};
use crate::event::Event;
use crate::state::{AppState, VolumeSummary};

pub use grid::SweepGrid;

/// A product the user can select for display. Distinct from
/// `nexrad_decoder::ProductKind` because it also covers products the
/// decoder never sees (Echo Tops, VIL) and excludes the moments Q8
/// deferred (PHI, CFP).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DisplayProduct {
    Reflectivity,
    Velocity,
    SpectrumWidth,
    Zdr,
    Cc,
    EchoTops,
    Vil,
}

impl DisplayProduct {
    /// The five products gridded directly from a decoded sweep, paired with
    /// the decoder moment each comes from. Echo Tops and VIL are absent —
    /// they are volume-derived and have no source moment. Declaration order
    /// doubles as display order: `grid_all_base_products` grids in this
    /// order, which is also `DisplayProduct`'s `Ord` order, so a
    /// `Vec<Arc<SweepGrid>>` built by iterating it is sorted for free.
    pub const BASE: [(DisplayProduct, ProductKind); 5] = [
        (DisplayProduct::Reflectivity, ProductKind::Ref),
        (DisplayProduct::Velocity, ProductKind::Vel),
        (DisplayProduct::SpectrumWidth, ProductKind::SpectrumWidth),
        (DisplayProduct::Zdr, ProductKind::Zdr),
        (DisplayProduct::Cc, ProductKind::Rho),
    ];

    /// Every product this stage knows about, base and derived, in display
    /// order. Backs `palette::load_all`'s iteration and anywhere else that
    /// needs the full set rather than just the sweep-gridded ones.
    pub const ALL: [DisplayProduct; 7] = [
        DisplayProduct::Reflectivity,
        DisplayProduct::Velocity,
        DisplayProduct::SpectrumWidth,
        DisplayProduct::Zdr,
        DisplayProduct::Cc,
        DisplayProduct::EchoTops,
        DisplayProduct::Vil,
    ];

    /// The decoder moment this product is gridded from, or `None` for a
    /// volume-derived product (Echo Tops, VIL) that has no source moment.
    pub fn source_moment(self) -> Option<ProductKind> {
        Self::BASE.iter().find(|(p, _)| *p == self).map(|(_, k)| *k)
    }

    /// Echo Tops / VIL: one grid per volume, on the ground-range axis, with
    /// no tilt. Every base-vs-derived branch in the tree asks this.
    pub fn is_derived(self) -> bool {
        self.source_moment().is_none()
    }

    /// Inverse of the [`std::fmt::Display`] impl (stage-4-first-pixels.md S4-W7 §10): parses the
    /// user-facing short name back to a product. Round-trips over
    /// [`Self::ALL`] — the `config` `view.product` key and any future
    /// CLI/flag use this rather than inventing a second name set, which
    /// would violate DRY and drift.
    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|p| p.to_string() == s)
    }
}

impl std::fmt::Display for DisplayProduct {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Reflectivity => "ref",
            Self::Velocity => "vel",
            Self::SpectrumWidth => "sw",
            Self::Zdr => "zdr",
            Self::Cc => "cc",
            Self::EchoTops => "echo_tops",
            Self::Vil => "vil",
        })
    }
}

/// What the compute layer hands the applier. Distinct from `AssemblyEvent`
/// because everything below this point deals in grids, not radials.
pub enum StateUpdate {
    SweepGridded {
        elevation_number: u8,
        elevation_deg: f32,
        /// Commanded cut angle (ADR-0031 §2), from `AssemblyEvent::SweepClosed`.
        cut_deg: f32,
        volume: VolumeId,
        vcp_number: u16,
        /// One entry per base product actually present on this sweep,
        /// sorted by `DisplayProduct` (see `BASE`'s doc comment).
        grids: Vec<Arc<SweepGrid>>,
    },
    DerivedComputed {
        volume: VolumeId,
        vcp_number: u16,
        /// EchoTops, Vil — whichever could be derived.
        grids: Vec<Arc<SweepGrid>>,
    },
    VolumeClosed {
        summary: VolumeSummary,
    },
    /// Pass-through for the assembler's observability events, which the
    /// compute layer neither consumes nor interprets.
    Info(AssemblyEvent),
}

/// No VCP flown by WSR-88D approaches this many elevation cuts; a retained
/// set larger than this means a volume is stuck open and must not be
/// allowed to grow without bound (stage-3-compute-layer.md S3-W2 §5.4).
const RETAINED_ELEVATION_CAP: usize = 40;

/// Reflectivity grids retained across an accumulating volume, one per
/// closed elevation, in closure order — needed to derive Echo Tops/VIL at
/// volume close (stage-3-compute-layer.md §7.2) and free to hold because `AppState` already owns the
/// same allocations (`Arc` clones only). Bounded per stage-3-compute-layer.md §5.4: a volume that
/// never closes must not turn this into a slow leak.
pub(crate) struct RetainedTilts {
    tilts: Vec<Arc<SweepGrid>>,
}

impl RetainedTilts {
    pub(crate) fn new() -> Self {
        Self { tilts: Vec::new() }
    }

    /// Keep `grid` if it is the sweep's reflectivity product. Returns an
    /// event if the cap was hit and the oldest retained tilt was dropped.
    fn offer(&mut self, grid: &Arc<SweepGrid>) -> Option<Event> {
        if grid.product != DisplayProduct::Reflectivity {
            return None;
        }
        self.tilts.push(Arc::clone(grid));
        if self.tilts.len() > RETAINED_ELEVATION_CAP {
            let dropped = self.tilts.remove(0);
            return Some(Event::RetainedGridSetBounded { dropped_elevation_number: dropped.elevation_number });
        }
        None
    }

    fn take(&mut self) -> Vec<Arc<SweepGrid>> {
        std::mem::take(&mut self.tilts)
    }

    fn clear(&mut self) {
        self.tilts.clear();
    }
}

/// The compute stage for one assembly event: grids a closed sweep, and
/// derives Echo Tops/VIL when a volume completes. Returns the updates for
/// the applier in the order they must be applied (`DerivedComputed` before
/// `VolumeClosed`). `retained` is the accumulating volume's reflectivity,
/// owned by the caller's chain (`pipeline::chain`).
///
/// Gridding runs inline on the caller's thread, one sweep at a time — the
/// unit's own thread, so it delays nothing but that unit's next chunk, and
/// at most one grid job per unit runs at once. That bound is what keeps the
/// "no rayon yet" decision (ADR-0005 erratum) honest. A panic here unwinds the whole
/// unit, which `pipeline::supervise` restarts: the same recovery path as a
/// panic anywhere else in the chain, not a new failure mode.
pub(crate) fn handle_event(event: AssemblyEvent, state: &AppState, retained: &mut RetainedTilts) -> Vec<StateUpdate> {
    match event {
        AssemblyEvent::SweepClosed { sweep, volume, vcp_number, cut_deg } => {
            let elevation_number = sweep.elevation_number;
            let elevation_deg = sweep.elevation_deg;
            let (grids, events) = grid::grid_all_base_products(&sweep, cut_deg);
            // The radials are not needed once gridded (`state` module doc).
            drop(sweep);
            for event in events {
                state.report(event);
            }
            for grid in &grids {
                if let Some(event) = retained.offer(grid) {
                    state.report(event);
                }
            }
            vec![StateUpdate::SweepGridded { elevation_number, elevation_deg, cut_deg, volume, vcp_number, grids }]
        }
        AssemblyEvent::VolumeClosed { volume } => {
            let summary = VolumeSummary::from_scan(&volume);
            let mut updates = Vec::with_capacity(2);
            if volume.status == VolumeStatus::Complete {
                let (derived_grids, events) = derived::compute_derived(&retained.take());
                for event in events {
                    state.report(event);
                }
                if !derived_grids.is_empty() {
                    updates.push(StateUpdate::DerivedComputed {
                        volume: summary.volume,
                        vcp_number: summary.vcp_number,
                        grids: derived_grids,
                    });
                }
            }
            retained.clear();
            updates.push(StateUpdate::VolumeClosed { summary });
            updates
        }
        other => vec![StateUpdate::Info(other)],
    }
}

#[cfg(test)]
mod tests {
    use super::DisplayProduct;

    #[test]
    fn display_product_parse_round_trips_over_all() {
        for product in DisplayProduct::ALL {
            let name = product.to_string();
            assert_eq!(DisplayProduct::parse(&name), Some(product), "{name} must round-trip");
        }
    }

    #[test]
    fn display_product_parse_rejects_unknown() {
        assert_eq!(DisplayProduct::parse("bogus"), None);
        assert_eq!(DisplayProduct::parse(""), None);
        assert_eq!(DisplayProduct::parse("REF"), None, "parse is case-sensitive on the canonical short name");
    }
}
