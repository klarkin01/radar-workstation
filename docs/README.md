# Documentation Index

## Start here

Read in this order:

1. [`PHILOSOPHY.md`](PHILOSOPHY.md) — the design principles that govern every other
   decision in this repository. Predates and supersedes the architecture and the ADRs.
2. [`REQUIREMENTS.md`](REQUIREMENTS.md) — what the application must do, must not do,
   and what is still open.
3. [`architecture/overview.md`](architecture/overview.md) — technology stack, project
   structure, subsystem breakdown.
4. [`adr/`](adr/) — the ADR index below, one record per significant technical decision.

## Top-level documents

| Document | Description |
|---|---|
| [`PHILOSOPHY.md`](PHILOSOPHY.md) | Design principles: Instrument Principle, Stability as Ethics, Lightweight by Design, Security as First-Class, Restraint is a Feature. |
| [`REQUIREMENTS.md`](REQUIREMENTS.md) | Functional and non-functional requirements, including which ones are blocked on an open design question. |
| [`open-questions.md`](open-questions.md) | Unresolved design questions, what they block, and (as of this index) a resolution log for questions already closed. |
| [`dependency-inventory.md`](dependency-inventory.md) | Point-in-time audit of the dependency graph against `PHILOSOPHY.md`, as of `74a1065` (2026-07-29). Superseded for current state by `plans/dependency-inventory-remediation.md` §9 — see the banner at the top of the document. |
| [`documentation-inventory.md`](documentation-inventory.md) | Point-in-time audit of this documentation set against the code, as of `d46042c` (2026-07-30). The evidence base for `plans/documentation-remediation.md`. |
| [`project-inventory.md`](project-inventory.md) | Point-in-time audit of the project against the v1.0 scope boundary, as of `668b1ca` (2026-07-30) — what exists, what doesn't, and the order the missing work should be taken up in. Superseded for current state by each stage plan's own Results section — see the banner at the top of the document. |

## Architecture (`architecture/`)

| Document | Description |
|---|---|
| [`overview.md`](architecture/overview.md) | Entry point: technology stack, project structure tree, subsystem overview, implementation status. |
| [`data-flow.md`](architecture/data-flow.md) | How data moves from external sources (the NEXRAD chunk stream, and surface observations from AWC; tile providers and placefiles are post-v1.0) through the pipeline to the display. |
| [`rendering.md`](architecture/rendering.md) | How the application draws to the screen: the egui/wgpu split, projection, layer order, texture generation. |
| [`nexrad-binary-format.md`](architecture/nexrad-binary-format.md) | Complete byte-level layout of every NEXRAD structure the decoder parses — chunk envelopes, message headers, block layouts. Ground truth for the decoder, confirmed against fixture files. |
| [`nexrad-data-types.md`](architecture/nexrad-data-types.md) | High-level summary of the four NEXRAD Level II data types (`-S`/`-I`/`-E` chunks, archive volumes) and their role in the application. |

## Architectural Decision Records (`adr/`)

All decisions below are `Accepted` unless noted otherwise. See each ADR for the full
context, alternatives considered, and consequences.

| ADR | Title |
|---|---|
| [0001](adr/0001-use-rust.md) | Use Rust as the implementation language |
| [0002](adr/0002-use-egui.md) | Use egui as the UI framework |
| [0003](adr/0003-use-wgpu.md) | Use wgpu for radar data rendering |
| [0004](adr/0004-use-tokio.md) | Use tokio for asynchronous I/O |
| [0005](adr/0005-use-rayon.md) | Use rayon for compute parallelism |
| [0006](adr/0006-bundle-shapefiles.md) | Bundle shapefiles for basemap vector data |
| [0007](adr/0007-tile-providers.md) | Pluggable XYZ tile providers for background imagery |
| [0008](adr/0008-custom-decoder.md) | Implement a custom NEXRAD Level II decoder |
| [0009](adr/0009-open-source.md) | Release under an open source license (Apache-2.0) |
| [0010](adr/0010-workspace-structure.md) | Cargo workspace structure |
| [0011](adr/0011-chunk-stream-data-source.md) | Target the real-time chunk stream as primary data source |
| [0012](adr/0012-volume-assembly-state-machine.md) | Volume assembly state machine and missing chunk handling |
| [0013](adr/0013-http-client.md) | HTTP client dependency for S3 data acquisition — **Superseded by ADR-0014** |
| [0014](adr/0014-http-ingest-own-the-boundary.md) | Own the HTTP boundary — replace reqwest with a workspace-local client (`crates/http-ingest`) |
| [0015](adr/0015-bzip2.md) | Use bzip2 for NEXRAD chunk decompression |
| [0016](adr/0016-quick-xml.md) | Use quick-xml for S3 `ListObjectsV2` response parsing |
| [0017](adr/0017-bytes.md) | Use bytes for zero-copy buffer handoff |
| [0018](adr/0018-shared-application-state.md) | Shared application state structure (Q4) — erratum (2026-08-05): grids replace raw sweeps, `VolumeSummary` replaces `Arc<VolumeScan>` |
| [0019](adr/0019-config-format.md) | Configuration file format — workspace-local parser, not toml/serde |
| [0020](adr/0020-product-texture-representation.md) | Product texture representation — quantised R8 grid + 256-entry palette LUT, per-sweep native dimensions (Q17); amends FR-RP-6 |
| [0021](adr/0021-colour-table-format.md) | Colour table format — GRLevelX `.pal` subset (Q11) |
| [0022](adr/0022-render-loop-hosting.md) | Window, event loop, and render-pass hosting — winit + wgpu + egui-wgpu + egui-winit, not eframe |
| [0023](adr/0023-radar-sampling-in-screen-space.md) | Radar sampling in screen space — full-screen triangle, per-pixel inverse map, `R8Uint` + LUT |
| [0024](adr/0024-gpu-adapter-selection.md) | GPU adapter selection — match the connected display, verify by bring-up, `RADAR_GPU` override; supersedes ADR-0022's `PowerPreference::LowPower` |
| [0025](adr/0025-bundled-overlay-geometry.md) | Bundled overlay geometry — build-time bake, no runtime parser (Q15); supersedes ADR-0006's parser clause |
| [0026](adr/0026-tile-http-boundary.md) | The tile HTTP boundary — one `http-ingest` engine, two policy crates (`s3-fetch`, `tile-fetch`); no redirects, ever (Q16); amends ADR-0014's scope boundaries. **Implementation deferred to post-v1.0 by ADR-0027**, except the `Bucket` enum |
| [0027](adr/0027-tile-image-decoding.md) | Tile image decoding — the tile subsystem is deferred to post-v1.0 and v1.0 ships a vector-only basemap; the codec answer (`png` + `jpeg-decoder`, dimension-gated, `catch_unwind`-contained) is recorded for when it returns (Q18, and Q5/Q7 with it) |
| [0028](adr/0028-city-labels.md) | City labels — Natural Earth 10m `populated_places` as a provisional, known-sparse source; a bundle label index + UTF-8 string table; a screen-space declutter pass; drawn by egui at `Order::Background`, which is compositing slot 9 (Q19); amends ADR-0025 §1–§4 and adds FR-MU-7 |
| [0029](adr/0029-primary-roads-simplification.md) | TIGER Primary Roads simplification — the layer measures 3,589,114 points, 8.0× the other three combined, and the 700 km filter keeps 100% of it; unsimplified it is 57.29 MB of GPU buffers against a 128 MB target. Douglas–Peucker at ε = 30 m, primary roads only — half a pixel at `view::MIN_M_PER_PX` and 8.3× finer than a 250 m gate, and deliberately *not* coupled to either constant (Q20); amends ADR-0025 §2 and §6 |
| [0030](adr/0030-volume-history-retention.md) | Volume history retention. A frame is one volume holding only its own sweeps, and the merged live view is a read-time fold. Retained as whole frames under `history.frames` and `history.budget_mb` (defaults 12 / 320 MB), oldest evicted first and the newest never. GPU residency is a bounded, pure plan. Amends the 200 MB per-instance target to `< 200 MB + history.budget_mb` (Q25). Supersedes ADR-0018's retention paragraph |
| [0031](adr/0031-timeline-semantics.md) | Timeline semantics. A loop position is a volume, not a sweep. A tilt is its Message 5 commanded cut angle (`CutKey`), not `elevation_number` or a measured-angle tolerance, with a measured-angle fallback that fails conservatively. One D-3 grid-selection rule (`compute::cut::best_at_cut`) everywhere. A non-live position shows only its own volume's sweeps, and a frame lacking the selection says so and is skipped. Residency follows the focus frame. Age always measures the live feed beside a LIVE / PAUSED / LOOP badge (CK-20, CK-22, CK-25, CK-26) |
| [0032](adr/0032-map-vectors-over-radar.md) | Map vectors composite over radar. Radar moves to layer 3 and counties, states/coastline and highways to layers 4–6, drawn over it with alpha 0.80–0.90; layers 7–10 are unchanged. Colours chosen by measured CIELAB ΔE against every bundled palette (near-white states, rose highways, grey counties). Pass 1's order is written once, in `render::Scene::draw`. Amends FR-DR-3 and the Stage 5 rule that the underlay must not compete with radar |
| [0033](adr/0033-launch-backfill.md) | Launch backfill from the chunk bucket. After the live volume arrives, a separate supervised task, with its own connection, assembler and chain, fetches up to `history.frames − 1` volumes behind it, newest first, and stops at `history.budget_mb`. `FrameRing::behind_mut` inserts behind the head and never displaces it. Progress shows as "Backfill k/N", and `history.backfill = false` turns it off. Measured: ~43 s to fill, peak RSS 482 MiB against the 520 MB target. Adds FR-DA-11 (Stage 6a D1, CK-21) |
| [0034](adr/0034-placefiles-deferred.md) | Placefiles deferred to post-v1.0. FR-DA-7 and FR-PF-1…6 are deferred, and Q6 and Q21–Q24 are closed with them. The exposures that come with the feature (destinations nobody can list, third-party geometry over live radar, an image decoder on network input) cannot be contained away. The way back is local-file sources only. The parked design is `design/placefiles.md` |
| [0035](adr/0035-surface-observations.md) | Surface observations from METAR (Q26). One fixed host (`AWC_HOST`, `AwcClient::new()` with no host argument), opt-in behind `obs.enabled` (default `false`), raw text, an owned token-tolerant decoder. A built-in 7,738-station table, generated from AWC's own cache, merges with an operator file through one parser. Batches of 40 ids with a halving retry against AWC's silent 400-entry cap. Reports are time-matched to the loop. Station plots are egui shapes rotated to local north, decluttered in one pass with the labels. Amends BC-1, FR-CP-1, FR-DR-3 layer 7 and ADR-0014's scope, and departs from the ADR-0006 erratum for this one table |

## Plans (`plans/`)

A plan document is an executable work plan: scope, ordering, and acceptance criteria
written before the work starts. Plans are retained after execution — the `§9 Results`
(or equivalent) section becomes the record of what was actually done and measured, not
just what was intended.

A plan's body is frozen once executed. Its `**Status:**` line is not: the implementing
session updates it to `Implemented YYYY-MM-DD — see §N Results` (or `Superseded by …`)
in the same change that fills in Results. The Status column below mirrors that line.

| Document | Status | Description |
|---|---|---|
| [`0014-http-ingest-implementation.md`](plans/0014-http-ingest-implementation.md) | Implemented | Implementation plan for `crates/http-ingest` (ADR-0014). Landed in `4b694e0`. It has no Results section of its own. |
| [`dependency-inventory-remediation.md`](plans/dependency-inventory-remediation.md) | Implemented | Closed most of `dependency-inventory.md`'s findings (E-02 through E-06); also where E-11 and E-12 were found and fixed. Its §9 Results is the authoritative account of the current dependency posture. |
| [`documentation-remediation.md`](plans/documentation-remediation.md) | This document's own remediation plan | Addresses `documentation-inventory.md`'s eleven findings, including writing this index. |
| [`stage-0-1-close-the-acquisition-path.md`](plans/stage-0-1-close-the-acquisition-path.md) | Implemented | Volume assembly state machine (ADR-0012), `-S` metadata decoding, poller skipped-volume recovery, decoder hardening. Its §8 Results is the authoritative account of what was measured. |
| [`stage-2-make-the-application-exist.md`](plans/stage-2-make-the-application-exist.md) | Implemented | Answers Q4 (ADR-0018); runtime/supervision skeleton; bundled site list; configuration persistence (ADR-0019). `main.rs` is a real, runnable program as of this plan. Its §12 Results is the authoritative account of what was measured. |
| [`stage-3-compute-layer.md`](plans/stage-3-compute-layer.md) | Implemented | Answers Q8, Q9, Q11, Q17 (ADR-0020, ADR-0021); the compute layer (`compute::grid`/`palette`/`geometry`/`derived`) grids every in-scope product per sweep and derives Echo Tops/VIL per volume, wired into the pipeline as a fourth stage. Its §15 Results is the authoritative account of what was measured. |
| [`stage-4-first-pixels.md`](plans/stage-4-first-pixels.md) | Implemented | Adds ADR-0022, ADR-0023, ADR-0024; the winit/wgpu/egui render loop draws the selected gridded product in azimuthal-equidistant projection with pan/zoom, keyboard product and sweep switching, a cursor readout, a legend, and a status bar. Its §16 Results is the authoritative account of what was measured — including the on-screen verification it could not complete. |
| [`stage-5-map-underlays.md`](plans/stage-5-map-underlays.md) | Implemented | Implements ADR-0025, ADR-0028, ADR-0029 (the baked overlay bundle, city labels, road simplification) and ADR-0026's `Bucket` enum: compositing layers 3–5, 8 and 9. No new open questions and no dependency delta. Its §18 Results is the authoritative account of what was measured. |
| [`render-adapter-selection.md`](plans/render-adapter-selection.md) | Implemented | GPU adapter selection (ADR-0024): match the connected display, verify by surface bring-up, `RADAR_GPU` override. Its §10 Results records the verification on the reproducing hybrid-GPU machine. |
| [`stage-6a-time-handling.md`](plans/stage-6a-time-handling.md) | In progress (Parts A, B, C, D1 done; D2–D4 after the tokio removal) | Parent plan for Stage 6a, which runs before Stage 6 (placefiles). Covers stale data and the wrap (A), history retention (B), timeline controls (C), and reach beyond the live stream (D). |
| [`stage-6a-part-a-stale-data.md`](plans/stage-6a-part-a-stale-data.md) | Implemented | Wrap-aware volume selection (`ingest::volume_seq`), a self-healing poller, and the scan-age readout. Errata on ADR-0011/0014. Its §9 Results is the record. |
| [`stage-6a-part-b-retain-history.md`](plans/stage-6a-part-b-retain-history.md) | Implemented | Volume history retention (ADR-0030): `state::history`, the `history.*` config keys, and GPU residency in `render::radar`. Its §10 Results is the record. |
| [`stage-6a-checkpoint.md`](plans/stage-6a-checkpoint.md) | In progress (A1–A7 done; A8 merge next). No longer the ordering of the work | Audit after Stage 6a Parts A–B. Covers documentation drift (CK-01–CK-15), the cleanup steps, the decisions Part C must make before it is planned, and what follows it. |
| [`stage-6a-part-c-timeline.md`](plans/stage-6a-part-c-timeline.md) | Implemented (code and tests; windowed validation §6 and the VmHWM run pending, see its §10) | The timeline (ADR-0031, FR-TL-1 to FR-TL-10): `compute::cut`, `render::timeline`, the scrubber and mode badge, the focus-frame residency rule, and the `timeline.*` config keys. Its §10 Results is the record. |
| [`../design/surface-obs.md`](../design/surface-obs.md) | Implemented (code, tests, docs; the windowed §10 checks are pending, see its §13.4) | Stage 6 as revised: surface observations from METAR (ADR-0034, ADR-0035). Its §13 Results is the record. `design/placefiles.md`, the plan it supersedes for v1.0, is parked. |
| [`../design/tokio-spike.md`](../design/tokio-spike.md) | Spike; Option C (full removal) decided 2026-12-02 | **The next work item.** Why tokio is being removed: how it is used, its dependency and advisory record, the options considered, and the target design (std threads, blocking `std::net`, synchronous rustls). |
| [`../design/tokio-removal-spike.md`](../design/tokio-removal-spike.md) | Spike, the work list. Plan to follow | Modularity assessment of the concurrency code, then the work items: make it modular first (M-), remove tokio (R-), verification gates (V-), docs (D-), and the questions the plan must answer. |
