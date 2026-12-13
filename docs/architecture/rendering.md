# Rendering

*How the application draws to the screen. For how data arrives at the render loop,
see [data-flow.md](data-flow.md). For the principles governing these choices, see
[PHILOSOPHY.md](../PHILOSOPHY.md).*

---

## Overview

Every frame, the render loop reads from shared application state and produces a complete
image. It never blocks on I/O, never initiates a network request, and never performs
product computation. It reads, it draws, it presents. That is all.

The render loop is split between two systems that share a window but not a render
pipeline:

- **wgpu** renders all geospatial content — map imagery, vector overlays, and radar data.
- **egui** renders all UI chrome — menus, toolbars, panels, labels, and controls.

egui is drawn last, on top of wgpu output, every frame.

---

## Frame Lifecycle

```
1. Begin frame
      │
      ▼
2. Acquire read lock on AppState (brief)
      │
      ▼
3. Upload any new textures to GPU
   (new radar scan, new map tiles — only when state has changed)
      │
      ▼
4. wgpu render pass — geospatial content
   (see Layer Rendering Order below)
      │
      ▼
5. egui render pass — UI chrome
      │
      ▼
6. Present frame to display
      │
      ▼
7. Release read lock, sleep until next frame
```

Texture uploads (step 3) only occur when new data has arrived. During steady-state
display between scans, the GPU renders from already-uploaded textures. CPU involvement
per frame is minimal.

---

## GPU Adapter Selection

*Added 2026-08-28, Stage 4 follow-up ([ADR-0024](../adr/0024-gpu-adapter-selection.md)).
Supersedes S4-a's `PowerPreference::LowPower`.*

The render loop must run on the GPU that **drives the display**. On a hybrid-GPU Linux
box the lowest-power adapter is the integrated one, which frequently drives no connected
output; a compositor that scans out only on the discrete GPU rejects the integrated
adapter's swapchain dmabufs asynchronously, and the Wayland connection is torn down
several frames after a "successful" init.

So `render/gpu.rs` does not express a power preference. It enumerates every Vulkan/GL
adapter, then `render/adapter.rs` **ranks** them: an adapter whose PCI address (or, on the
GL backend, whose vendor/device id) matches a `connected` DRM connector discovered from
`/sys/class/drm` wins; with no display information discoverable, a presentable discrete
GPU is the tiebreak; a non-presentable adapter and (unless nothing else can present) a
software rasteriser are excluded. Ranking is a prediction, so it is **verified by
bring-up**: the first candidate that requests a device, configures the surface without a
validation error, and yields one frame is kept. Exhausting the list is a clean
`NoPresentableAdapter` error naming every adapter tried.

A post-init presentation loss (the dmabuf case, which bring-up cannot catch) is turned
into an accurate `PresentationLost` message — by a guard on the reconfigure path, and, as
a fallback, by mapping any event-loop error that lands within 10 s of the first frame to
the same cause. Never a bare `Exit Failure: 1`, and never a mid-session adapter switch.

**Override.** `RADAR_GPU` bypasses ranking (not the bring-up check): a PCI address
(`0000:01:00.0`), a case-insensitive adapter-name substring (`nvidia`), or `discrete` /
`integrated`. An unmatched value lists the available adapters and exits non-zero.
`WGPU_BACKEND` still pins the backend; nothing else in the environment affects selection.

The startup line names the adapter and why it was chosen, e.g.
`GPU: NVIDIA GeForce RTX 4070 SUPER (Vulkan, 0000:01:00.0) — matched connected display`.

---

## Coordinate System

All geospatial rendering uses a single coordinate space: **azimuthal equidistant
projection centered on the active radar site.** This is the conventional projection
for single-site radar display. It preserves distance and direction from the site,
which is the correct reference frame for radar interpretation.

The coordinate transform pipeline is:

```
NEXRAD polar coords          Geographic coords (WGS84)
(range, azimuth, elevation)  (lat, lon)
         │                         │
         ▼                         ▼
    Cartesian (km)     →    Azimuthal equidistant (km)
    centered on site         centered on site
              │
              ▼
         Screen pixels
         (zoom + pan)
```

Vector overlay data is projected from WGS84 into azimuthal equidistant coordinates once
at site load, not at render time. The GPU receives already-projected geometry. See
Vector Overlay Rendering below and ADR-0025.

Map imagery tiles are fetched in Web Mercator (the XYZ tile standard) and reprojected
on the GPU via a vertex shader. Tile reprojection is a one-time cost per tile, cached
with the tile texture.

---

## Layer Rendering Order

Layers are composited by wgpu in this order, back to front:

| Order | Layer | Source | Notes |
|---|---|---|---|
| 1 | Background | Solid color | Dark by default. Always present. |
| 2 | Terrain imagery | XYZ tile cache | **Unpopulated in v1.0** — the tile subsystem is deferred to post-v1.0 (ADR-0027). The slot is retained so the order is not re-litigated when it returns; nothing draws here today. Optional and toggleable when built. |
| 3 | Radar data | Selected gridded product texture | The primary content. Alpha-composited over layers 1–2; no-data is transparent (FR-DR-4). |
| 4 | County boundaries | Baked overlay bundle (Natural Earth 10m) | Always visible, drawn over the radar (ADR-0032). The least prominent line. ADR-0025. |
| 5 | State / country boundaries | Baked overlay bundle (Natural Earth 10m) | Always visible, drawn over the radar (ADR-0032). Distinguished from counties by colour/opacity contrast, not line width — wgpu `LineList` primitives have no width control, so both are 1 px. |
| 6 | Major highways | Baked overlay bundle (TIGER/Line Primary Roads, Douglas–Peucker ε = 30 m) | Toggleable (`H`, persisted). Shown at all zoom levels. Simplified at bake time — 30 m is half a pixel at `view::MIN_M_PER_PX` and 8.3× finer than a 250 m gate; the source carries a vertex every 87.7 m. **13 of 163 sites have no coverage** (overseas DoD, interior Alaska, outer Hawaii) — TIGER is a US product; those sites' road layer draws nothing and reports nothing (confirmed by offscreen render, PABC). Drawn over the radar (ADR-0032). ADR-0029. |
| 6a | Reference geometry | Range rings, azimuth spokes, active site marker (Stage 4) | `LineList` in world metres through the view uniform. Toggled by `R`, persisted. Drawn above the map lines, so a boundary never covers a range ring or the site marker. Ring labels drawn by egui. |
| 7 | Surface observations (ADR-0035) | METAR from `aviationweather.gov`, placed by the station table (`obs/stations.txt` + the operator's file) | Station plots drawn by egui at `Order::Background`, in the label painter before the labels — no wgpu pipeline, no texture. Toggleable (`O`, persisted); fetched only when `obs.enabled = true`. Time-matched to the displayed volume. Placefiles, which held this slot, are deferred (ADR-0034). |
| 8 | Radar site markers | Bundled site list | Every other bundled site (the active site's marker is layer 6a), projected against the active site at renderer init (Stage 5). Not clickable; runtime site selection is Stage 7. ICAO labels share layer 9's declutter pass, entering at rank 0. |
| 9 | City labels | Baked overlay bundle (Natural Earth 10m `populated_places`) | Drawn by egui at `Order::Background`, which *is* compositing slot 9 — layers 1–8 are all wgpu and layer 10 is egui chrome, so there is no wgpu layer above this one. One screen-space declutter pass shared with layer 8's site labels (site labels win any collision — ADR-0028 §5 erratum, S5-g). No toggle. |

egui UI chrome is composited on top of all wgpu layers by the egui render pass.

**Map lines over radar (ADR-0032, 2026-11-24).** Until ADR-0032, counties, states and
highways were layers 3–5 *under* the radar (layer 6), and any echo hid them. They now
draw over it, slightly transparent (alpha 0.80–0.90), in colours chosen by measured
contrast against every bundled palette: near-white states/coastline, rose highways, mid-grey
counties as the least prominent line. Pass 1's order is written once, in
`render::Scene::draw`, which the offscreen read-back tests also call.

**Stage 5 status** (layer numbers as amended by ADR-0032)**:** layers 1, 3, 4, 5, 6, 6a, 8, and 9 all have a data source and a
renderer (`render::overlay`, `render::labels`) as of `docs/archive/plans/stage-5-map-underlays.md`.
**Layer 2 has no v1.0 data source at all** — the tile subsystem is deferred to post-v1.0
by ADR-0027 (closing Q18), so v1.0's basemap is vector-only. Layer 7 is surface
observations (Stage 6 as revised, ADR-0035); placefiles are deferred (ADR-0034). The two-pass frame (pass 1: clear + scene; pass 2: egui) did not
change when layers 4–6, 8, and 9 landed — they slot into pass 1 in this order, after the
radar draw as the table above shows.

---

## Radar Data Rendering

Radar data is the most performance-critical rendering path. The approach:

### Texture-Based Rendering

<!-- corrected 2026-08-05 (ADR-0020, Stage 3, S3-a): this section previously said
products are "pre-computed as RGBA textures." Measured against the 128 MB per-instance
GPU budget (§4.1) for the full seven-moment v1.0 set, RGBA does not fit (~200 MB);
R8 + a 256-entry palette LUT does (~50 MB). See ADR-0020 for the full arithmetic. -->

Each `(sweep, product)` is gridded by the compute layer as a single-channel 8-bit
texture (`compute::grid::SweepGrid`) — the grid cell *is* the raw NEXRAD value — plus a
256-entry RGBA palette lookup table (`compute::palette::ColorLut`, one per product) that
the fragment shader samples once per pixel. Both are uploaded to the GPU once per new
scan; the render loop draws the radar texture as a full-screen quad, alpha-composited
over the map layers below.

This means **no per-frame color mapping.** Colour mapping happens once in the compute
layer, at most 256 times per product per scan (`compute::palette::compile_lut`), not
once per gate and not once per frame. The GPU's fragment shader does one 1D texture
lookup per pixel; this is the primary reason the render loop is fast.

### Polar Grid Representation

<!-- corrected 2026-07-30: this section previously stated the grid as "1km range gates
× 1° azimuth bins × 230km range," described as "matching the native NEXRAD resolution."
That figure was off by a factor of four in range and two in azimuth against confirmed
data, and it contradicted FR-ND-3 (both resolution variants must be supported) by
discarding super-resolution at the render stage. Corrected below with figures measured
directly from the decoder and its fixtures, per
docs/archive/plans/documentation-remediation.md W7. See also
docs/architecture/nexrad-binary-format.md for the underlying byte-level layout. -->

The radar texture is generated on a polar coordinate grid. Measured from the five KDOX
VCP 35 (super-resolution) fixtures in `crates/nexrad-decoder/tests/fixtures/`, using
`ProductData::{gate_count, first_gate_m, gate_width_m}` and `Radial::{azimuth_deg,
azimuth_number}` (see `crates/nexrad-decoder/src/types/{product,radial}.rs`):

- **Gate width:** 0.25 km, uniform across every moment and every tilt observed.
- **First gate:** 2.125 km, uniform across every moment and every tilt observed.
- **Azimuthal spacing:** ~0.5° (measured 0.508° between consecutive azimuth numbers in
  the fixture set), consistent with super-resolution.
- **Maximum range varies by moment and by tilt**, not by a single fixed figure:

  | Tilt (elevation) | Reflectivity | Velocity / spectrum width | Dual-pol (ZDR/PHI/RHO/CFP) |
  |---|---|---|---|
  | 1 (~0.39°, surveillance split-cut) | 460.125 km (1832 gates) | absent on this cut | 300.125 km (1192 gates) |
  | 2 (~0.26°, Doppler split-cut) | 300.125 km (1192 gates) | 300.125 km (1192 gates) | absent on this cut |
  | 16 (~6.37°, highest measured tilt) | 174.125 km (688 gates) | 174.125 km (688 gates) | 174.125 km (688 gates) |

  The 230 km figure in the document this replaced does not match any measured
  moment/tilt combination.

**Standard-resolution geometry, measured 2026-07-31 (S1-W4d).** A real KTLH VCP 212
volume gave the decoder its first standard-resolution fixtures
(`crates/nexrad-decoder/tests/fixtures/ktlh_vcp212_*.bin`). Measured directly against
consecutive `az_angle` values across the full volume (also cross-checked against a full
KDOX VCP 35 volume in `downloads/KDOX_20260629_1811/`):

- **Gate width and first gate are identical to super-resolution** on the same site/VCP:
  0.25 km gates, 2.125 km first gate. Resolution does not change gate geometry.
- **Azimuthal spacing is the only thing that differs:** 1.0° (360 radials per 360°
  sweep) for standard-resolution elevations, vs. 0.5° (720 radials per sweep) for
  super-resolution ones — both measured directly, not assumed from the ICD.
- This also corrected `docs/architecture/nexrad-binary-format.md` §6.1: the `az_spacing`
  field's code meaning was previously documented backwards (code 1 was stated as 1.0°
  and code 2 as super-resolution 0.5°; measurement shows the reverse — code 1 is
  super-resolution, code 2 is standard-resolution).

FR-ND-3's requirement that the decoder support both variants is now verified against
real data. **Q17 is resolved (2026-08-05, Stage 3, S3-d):** neither a shared format nor
two per-resolution formats — each `SweepGrid` carries **its own native dimensions**
(`azimuth_count`, `gate_count`, `first_gate_m`, `gate_width_m`), taken as shader
uniforms, never padded, never upsampled. Once the representation is R8 + a 256-entry
palette LUT (ADR-0020), the premise behind "one format vs. two" stops applying: the
range dimension varies far more across measured tilts (688 to 1832 gates) than azimuth
resolution does (360 vs 720), so no fixed format is efficient regardless of resolution,
and a texture *array* — the one representation that would actually require uniform
dimensions — isn't needed, since only one (product, sweep) pair is drawn at a time.
Upsampling standard-resolution to super-resolution was rejected on a stronger ground
than memory: it would fabricate radials the antenna never measured. Full rationale in
[ADR-0020](../adr/0020-product-texture-representation.md).

The polar grid is mapped to the azimuthal equidistant projection coordinate space by the
vertex shader — that mechanism does not depend on the specific gate/azimuth resolution.

<!-- corrected 2026-08-28 (Stage 4, S4-b / ADR-0023): the mapping is done in the
**fragment** shader, not the vertex shader. The radar pass draws one full-screen
triangle; per covered pixel the fragment shader inverse-maps screen -> (ground range,
azimuth), converts ground range to slant range with the 4/3-earth model
(`compute::geometry::slant_range_and_height`'s closed form, skipped for the ground-range
derived products), computes the gate index and the azimuth slot
(`floor(az / spacing)`, matching `compute::grid::azimuth_slot`), does one `textureLoad`
against the `R8Uint` grid and one lookup into a 256-entry palette LUT uniform. There is
no mesh and no per-vertex projection; a pre-projected polar mesh was rejected because it
would re-introduce per-sweep CPU tessellation and break FR-RP-7. See ADR-0023 for the
rejected alternatives and their failure modes. -->

### Frame pacing (ADR-0022)

FR-DR-5's "target 60 fps" protects two things: that *interaction* is smooth, and that a
*new scan does not stutter*. Rendering 60 frames a second of an unchanged image in four
processes for a multi-hour session serves neither the operator nor the machine. So the
render loop is **redraw-on-demand plus a 2 Hz idle tick**: `ControlFlow::WaitUntil(now +
500 ms)`, with a redraw requested on any input event, on resize, on egui's own repaint
request (`viewport_output[..].repaint_delay`, honoured when shorter than the idle tick),
and on an idle tick when `AppState::snapshot().revision` changed or the time-derived
chrome text (data age) changed. `PresentMode::Fifo` (vsync) caps an interaction burst at
the display rate. 60 fps under sustained pan/zoom and no stutter on scan arrival are met
by measurement (`stage-4-first-pixels.md` §14), not by burning cycles when nothing is
happening.

### Transparency

Radar data below the minimum displayable threshold (typically 0 dBZ for reflectivity)
is rendered as fully transparent, allowing the map layers below to show through. This
is encoded in the alpha channel of the pre-computed texture.

### Multi-Sweep Display

Each elevation sweep is a separate texture. The active sweep is selected by the user.
Switching sweeps is a GPU state change (swap the active texture) — it does not require
re-fetching or re-computing data.

### GPU residency across retained history (Stage 6a Parts B–C, ADR-0030, ADR-0031)

FR-RP-7 ("product and sweep switches are GPU state changes only") is unchanged for the
*displayed* frame, but is now a statement about one frame among several retained ones,
not the whole cache. `render::radar::residency` is a pure function of `(frames,
selection, budget)`. Since Stage 6a Part C it plans around the **focus frame**
(ADR-0031 §5): the pinned frame while paused, the newest while live or playing
(`render::timeline::residency_focus`). In upload-priority order, these must be resident:

1. the displayed grid (in `Live` it may be carried forward from an older frame);
2. every grid of the focus frame;
3. the newest frame's selected grid;
4. the selected grid of every other retained frame, chosen by the one grid-selection
   rule (`compute::cut::best_at_cut` through `Frame::grid_at_cut`, ADR-0031 §3), keyed by
   the commanded cut angle, not `elevation_number`.

Only item 4 is budgeted, with the oldest frames dropping out first under a ~76 MB tail
budget (128 MB target, less the ~11.46 MB overlay, less the focus frame's own grids).
Items 1–3 are never dropped. `plan_sync` diffs that plan against the cache and is the
only thing that decides GPU contents. These properties are pure-tested, not just
believed:

- a product or tilt switch never re-uploads the frame on screen, including a paused
  older frame (FR-TL-10);
- playback of an already-resident selection uploads nothing (FR-TL-9);
- a focus change never evicts the newest frame's selected grid.

Uploads that must happen are rate-limited to 4 per frame (~5 MB, well under budget), in
residency's priority order. A product switch with a full tail resident therefore fills
over a few frames rather than stalling one, and the render loop requests an immediate
redraw while work remains.

### Timeline pacing (Stage 6a Part C, ADR-0031)

While playing, the render loop redraws once per frame step
(`ControlFlow::WaitUntil(next_step)` from `render::timeline::tick`), never continuously.
A stopped timeline adds no deadline, so it paces exactly as before (the 2 Hz idle tick
plus input and egui repaint requests). The playback clock is the render loop's own, not
a task's.

---

## Vector Overlay Rendering

<!-- corrected 2026-08-28 (ADR-0025, resolving Q15): this section previously said geometry
is "loaded from bundled shapefiles at startup and tessellated into GPU vertex buffers by
`lyon`." No shapefile parser and no tessellator ship. -->

County, state, country, and highway geometry ships as a single flat binary bundle baked at
build time by `utility/map-bake/` and compiled into the executable with `include_bytes!`
(ADR-0025). It holds `i32` coordinates in units of 1e-7 degrees — *geographic*, not
projected, because azimuthal equidistant is centred on the active site and the site is a
runtime choice.

At renderer init the bundle is projected into azimuthal equidistant metres — **synchronously,
on the main thread** (ADR-0025 §4 erratum: at Stage 5 the site is fixed for the process
lifetime, so there is exactly one projection, ever; the function itself is pure, so a
future runtime site change (Stage 7) moves the *call* onto a worker thread without
touching this code) — measured at ~25 ms over 729,234 points (KDOX,
release build; the ADR predicted ~21 ms) and uploaded as a `LineList` vertex buffer plus a
derived index buffer, then held for the lifetime of the site selection. The CPU-side copy is
dropped after upload. The whole basemap is ~6.42 MB of bundle and ~11.48 MB of GPU buffers
(729,234 vertices + 1,411,736 indices), 9% of the 128 MB per-instance target — matching
ADR-0029's 11.46 MB prediction to within the primary-roads simplification's normal
run-to-run variance.

Only the primary-roads layer is simplified. The three Natural Earth layers were measured as
adequate at native density and are baked untouched.

At render time, overlays are drawn as line primitives through the same view uniform
`render/reference.rs` uses for range rings. Pan and zoom are the uniform — the geometry
itself does not change.

This makes vector overlay rendering essentially free at runtime — a uniform write and a
draw call per layer — and there is no per-frame projection, no parsing anywhere in the
shipped binary, and no startup file I/O.

City labels (layer 9) ride in the same bundle but are **not** `LineList` geometry — see
City Labels below.

---

## City Labels

*Added 2026-08-30, [ADR-0028](../adr/0028-city-labels.md), resolving Q19.*

Labels are the one overlay layer that is text rather than geometry, so they take a
different path from layers 4–6 while sharing their bundle and their projection pass.

**Source and bundle.** Natural Earth 10m `populated_places`, filtered to the same 700 km
site footprint as the geometry layers: 1,216 of 7,342 records, ~27 KiB. The bundle carries
a label index and a UTF-8 string table (ADR-0025 §3). The runtime sees exactly
`{ lon, lat, rank, name }` — `rank` is a dense `u16`, ascending, normalised at bake time
from whatever importance signal the source happens to carry. Nothing source-specific
reaches the render path, which is what makes a denser source a regeneration rather than a
redesign.

The source is **provisional and known-sparse**: 19 labels inside a KDOX 230 km PPI, 2
inside 100 km. That is the design for v1.0, not a bug in the selection pass.

**Selection (the declutter pass).** Labels are chosen by a screen-space, rank-ordered
greedy collision cull, not by a fixed zoom threshold — labels appear as screen space opens
up. The pass:

- is **pure** — `(labels, &ViewState, viewport) -> Vec<PlacedLabel>` — and unit-tested
  without a window, the pattern `view.rs`, `input.rs` and `adapter.rs` already establish
  (`time.rs` moved library-side in Stage 6a Part A);
- is **render-loop owned**, alongside `ViewState`, and never enters `AppState` (ADR-0018).
  FR-NI-4's spatial-stability guarantee covers it: a new scan, a product switch, or a
  sweep switch must not change which labels are placed;
- **culls candidates against `ctx.available_rect()`** before placement, so labels are never
  hidden under the status bar or legend;
- is recomputed when the view or viewport changes, memoised otherwise.

Measured at KDOX, 1920×1080, against a deliberately dense source (Natural Earth is too
sparse to exercise it): 2,997 candidates → 254 placed at 230 km; 6,519 → 360 at 460 km.
The pass self-limits to ~250–360 labels regardless of how dense the source is. **At
Natural Earth density it will essentially never reject a candidate**, so it is tested with
synthetic dense input rather than by the shipped bundle.

**Drawing.** egui, in the existing egui pass, at `Order::Background` with its own
`LayerId` — the same mechanism `render/ui.rs::ring_labels` already uses for range-ring
labels. Because compositing layers 1–8 are all wgpu and layer 10 is egui chrome, egui's
lowest order is exactly slot 9: no ordering violation, and no second egui pass. Measured
against the pinned `egui 0.36.1`, 1920×1080, 12 pt: 500 labels cost 0.108 ms of
`run_ui` + `tessellate` (12,758 triangles), and panning costs the same as static, because
the galley cache keys on text and font rather than position.

`render/labels.rs` owns bundle access and selection; `render/ui.rs` draws — the same split
by which `reference.rs` computes `ring_labels()` and `ui.rs` paints them.

---

## Surface Observation Rendering (layer 7, ADR-0035)

Station plots (`render::obs`) are egui shapes, not wgpu geometry: the sky circle (a ring,
a filled convex sector for FEW/SCT/BKN, a disc for OVC, ⊗ for VV, `M` for missing), the
wind staff with half barbs, barbs and pennants (filled triangles), and text for
temperature, dewpoint, weather codes and sea-level pressure. Every primitive is painted
twice, a near-black shadow under light yellow `(255, 236, 140)`; the colour was chosen by
ADR-0032's measured-ΔE method (ADR-0035 §7).

- **Local north (D-9).** Wind direction is relative to true north *at the station*. In
  this site-centred azimuthal equidistant frame north rotates away from screen-up with
  distance, so each placed station carries `north_rad`, computed once at load by
  projecting a point 1 km north of it, and the barb is rotated by it.
- **Barb side.** Northern Hemisphere convention: barbs on the clockwise side of the
  staff, toward low pressure.
- **Declutter (D-10).** `render::labels::select` takes sized boxes with a key, and one
  pass runs over site labels, then station plots (table rank, then distance), then city
  labels. The selection is memoised on the view, the viewport, the obs revision, the
  display toggle and the matched time. A frame without pan, zoom, new data or a new
  minute costs nothing.
- **Time (D-8).** `render::timeline::time_context` gives the time to match: the wall clock
  (to the minute) when live, the displayed volume's start time otherwise. Each station
  shows its newest report at or before that time and no older than 90 minutes.

The render loop selects, lays out and paints. It never fetches, decodes or projects.

### Placefiles (deferred, ADR-0034)

Placefiles are not in v1.0. The parked design is summarised in
[ADR-0034's appendix](../adr/0034-placefiles-deferred.md#appendix-the-parked-design-in-brief). When they
return, layer 7 needs a new wgpu `TriangleList` pipeline for filled polygons (the only
`TriangleList` today is `render::radar`'s full-screen triangle), and the icon question
(Q23) reopens.

---

## Pan, Zoom, and Spatial Stability

Pan and zoom are implemented as a 2D view transform matrix applied as a uniform to all
geospatial render passes. The transform is applied on the GPU — no geometry is moved,
no textures are re-generated, no data is re-fetched when the user pans or zooms.

**Spatial stability** means the display does not jump, reflow, or reset when:
- A new scan arrives and replaces the previous one
- The active product or sweep is changed
- Surface observations update
- The window is resized

In all of these cases, the view transform is preserved. The user's spatial context
is never disrupted by data updates.

---

## Performance Targets

The targets are kept in one place, [REQUIREMENTS.md §4.1](../REQUIREMENTS.md) (NFR-P).
This table holds only what has been measured against them.

| Metric (REQUIREMENTS §4.1) | Measured | Source |
|---|---|---|
| Frame rate, steady state and interaction | Not measured on-device: the Stage 4 build environment was a nested compositor without Vulkan surface support. Offscreen render verified. | `stage-4-first-pixels.md` §16 |
| Frame rate impact of new scan arrival | `revision`-gated re-upload; `plan_sync` uploads only changed grids. Not timed on-device. | `render::radar` tests |
| Frame rate, idle (a design choice, not a §4.1 row) | ~2 fps by construction: `ControlFlow::WaitUntil(now + 500 ms)`. | [Frame pacing](#frame-pacing-adr-0022) |
| Time to first render after launch | Data path, 2026-12-05 (live KDOX, VCP 215, headless): first sweep 0.58–0.76 s at every launch phase after elevation 1 has closed, backfill on or off; 0.76 s at volume start with backfill on (backfill's previous volume). With `history.backfill = false`, a launch before elevation 1 has closed waits on the radar (about 15 s in VCP 35). GPU side not measured on-device. Palette load is < 50 ms (regression-guarded); pipeline compilation is the remaining cost. | [ADR-0033 §9](../adr/0033-launch-backfill.md#9-erratum-latency-to-first-render-2026-12-04) |
| Memory per instance, history disabled | Headless ~147 MB (Stage 3). Windowed VmHWM 328 MB on the hybrid-GPU development machine, of which ~126 MB is shared driver mappings (`Pss_Anon` 155 MB). | [ADR-0030 §5](../adr/0030-volume-history-retention.md) |
| Memory per instance, default history retention | A retained volume is 28–40 MB (VCP 35/12/212). At the 512 MiB default the 12-frame count binds on every measured VCP. Peak RSS during backfill at the old 320 MiB default: 449 MiB median. | [ADR-0037](../adr/0037-per-instance-memory-budget.md), [ADR-0033 §9.6](../adr/0033-launch-backfill.md#96-measured) |
| GPU memory per instance | 37.28 MB grids + 2.52 MB derived for one frame (Stage 3); with history, the resident set is bounded to a ~76 MB tail budget on top. Not measured on-device. | [ADR-0030](../adr/0030-volume-history-retention.md) |
| Texture uploads across a product/sweep switch (FR-RP-7) | **0**: `plan_sync` unit tests assert an empty upload list for both. | `render::radar` tests |

---

## What the Render Loop Does Not Do

- Does not fetch data from any network source.
- Does not decode NEXRAD files.
- Does not compute derived products or perform color mapping.
- Does not write to shared application state.
- Does not block on any lock for more than a frame.
