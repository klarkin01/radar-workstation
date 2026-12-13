# Documentation Index

## Start here

Read in this order:

1. [`PHILOSOPHY.md`](PHILOSOPHY.md) — the design principles that govern every other
   decision in this repository. Predates and supersedes the architecture and the ADRs.
2. [`REQUIREMENTS.md`](REQUIREMENTS.md) — what the application must do, must not do,
   and what is still open.
3. [`architecture/overview.md`](architecture/overview.md) — technology stack and
   subsystem breakdown.
4. [`adr/`](adr/) — the ADR index below, one record per significant technical decision.

## Top-level documents

| Document | Description |
|---|---|
| [`PHILOSOPHY.md`](PHILOSOPHY.md) | Design principles: Instrument Principle, Stability as Ethics, Lightweight by Design, Security as First-Class, Restraint is a Feature. |
| [`REQUIREMENTS.md`](REQUIREMENTS.md) | Functional and non-functional requirements, including which ones are blocked on an open design question. |
| [`open-questions.md`](open-questions.md) | Unresolved design questions, what they block, and a resolution log for questions already closed. |
| [`archive/`](archive/) | Point-in-time records: the executed plans and the 2026-07 inventories. Not maintained. |

## Architecture (`architecture/`)

| Document | Description |
|---|---|
| [`overview.md`](architecture/overview.md) | Entry point: technology stack and subsystem overview. |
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
| [0004](adr/0004-use-tokio.md) | Use tokio for asynchronous I/O — **Superseded by ADR-0036** |
| [0005](adr/0005-use-rayon.md) | Use rayon for compute parallelism — deferred pending measurement (erratum); gridding runs on the pipeline thread (ADR-0036 erratum) |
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
| [0030](adr/0030-volume-history-retention.md) | Volume history retention. A frame is one volume holding only its own sweeps, and the merged live view is a read-time fold. Retained as whole frames under `history.frames` and `history.budget_mb` (defaults 12 / 512 MiB, ADR-0037), oldest evicted first and the newest never. GPU residency is a bounded, pure plan. Amends the 200 MB per-instance target to `< 200 MB + history.budget_mb` (Q25). Supersedes ADR-0018's retention paragraph. §5's default budget is amended by ADR-0037 |
| [0031](adr/0031-timeline-semantics.md) | Timeline semantics. A loop position is a volume, not a sweep. A tilt is its Message 5 commanded cut angle (`CutKey`), not `elevation_number` or a measured-angle tolerance, with a measured-angle fallback that fails conservatively. One D-3 grid-selection rule (`compute::cut::best_at_cut`) everywhere. A non-live position shows only its own volume's sweeps, and a frame lacking the selection says so and is skipped. Residency follows the focus frame. Age always measures the live feed beside a LIVE / PAUSED / LOOP badge (CK-20, CK-22, CK-25, CK-26) |
| [0032](adr/0032-map-vectors-over-radar.md) | Map vectors composite over radar. Radar moves to layer 3 and counties, states/coastline and highways to layers 4–6, drawn over it with alpha 0.80–0.90; layers 7–10 are unchanged. Colours chosen by measured CIELAB ΔE against every bundled palette (near-white states, rose highways, grey counties). Pass 1's order is written once, in `render::Scene::draw`. Amends FR-DR-3 and the Stage 5 rule that the underlay must not compete with radar |
| [0033](adr/0033-launch-backfill.md) | Launch backfill from the chunk bucket. After the live volume arrives, a separate supervised task, with its own connection, assembler and chain, fetches up to `history.frames − 1` volumes behind it, newest first, and stops at `history.budget_mb`. `FrameRing::behind_mut` inserts behind the head and never displaces it. Progress shows as "Backfill k/N", and `history.backfill = false` turns it off. Measured: ~43 s to fill, peak RSS 482 MiB against the 520 MB target. §9 (erratum, 2026-12-04): both fetch loops hand each chunk on as it arrives, so the first sweep is under 1 s at every launch phase. Adds FR-DA-11 (Stage 6a D1, CK-21) |
| [0034](adr/0034-placefiles-deferred.md) | Placefiles deferred to post-v1.0. FR-DA-7 and FR-PF-1…6 are deferred, and Q6 and Q21–Q24 are closed with them. The exposures that come with the feature (destinations nobody can list, third-party geometry over live radar, an image decoder on network input) cannot be contained away. The way back is local-file sources only. |
| [0035](adr/0035-surface-observations.md) | Surface observations from METAR (Q26). One fixed host (`AWC_HOST`, `AwcClient::new()` with no host argument), opt-in behind `obs.enabled` (default `false`), raw text, an owned token-tolerant decoder. A built-in 7,738-station table, generated from AWC's own cache, merges with an operator file through one parser. Batches of 40 ids with a halving retry against AWC's silent 400-entry cap. Reports are time-matched to the loop. Station plots are egui shapes rotated to local north, decluttered in one pass with the labels. Amends BC-1, FR-CP-1, FR-DR-3 layer 7 and ADR-0014's scope, and departs from the ADR-0006 erratum for this one table |
| [0036](adr/0036-std-threads-no-async-runtime.md) | Std threads; no async runtime. Supersedes ADR-0004. The pipeline runs on named std threads, blocking `std::net` and synchronous rustls; `rt` is the one runtime boundary; supervision in place with `catch_unwind`; every blocking wait has a stated shutdown bound; one `Watch` primitive; DNS on a bounded helper thread; per-phase HTTP deadlines; tokio banned in `deny.toml`. Measured: lockfile 309 → 304, steady state 3 threads |
| [0037](adr/0037-per-instance-memory-budget.md) | Per-instance memory budget. The byte budget stays as the mechanism; defaults `history.frames = 12`, `history.budget_mb = 512`, so the frame count binds on every measured VCP; ceilings unchanged; < 712 MB per default instance. Amends ADR-0030 §5 and NFR-P's memory row |

## Archive (`archive/`)

Plans and spikes are written outside the repository. What they decide lands here as
ADRs, and what they measure lands in the ADR or architecture document that owns the
claim.

The documents below are point-in-time records, kept because ADRs and comments cite
them. They are not maintained, and their bodies are frozen. Current state is
[`README.md#status`](../README.md#status), the ADR index above and
[`REQUIREMENTS.md`](REQUIREMENTS.md).

| Document | Status | Description |
|---|---|---|
| [`0014-http-ingest-implementation.md`](archive/plans/0014-http-ingest-implementation.md) | Implemented | Implementation plan for `crates/http-ingest` (ADR-0014). Landed in `4b694e0`. It has no Results section of its own. |
| [`dependency-inventory-remediation.md`](archive/plans/dependency-inventory-remediation.md) | Implemented | Closed most of `dependency-inventory.md`'s findings (E-02 through E-06); also where E-11 and E-12 were found and fixed. |
| [`documentation-remediation.md`](archive/plans/documentation-remediation.md) | Implemented | Addressed `documentation-inventory.md`'s eleven findings, including writing the first version of this index. |
| [`stage-0-1-close-the-acquisition-path.md`](archive/plans/stage-0-1-close-the-acquisition-path.md) | Implemented | Volume assembly state machine (ADR-0012), `-S` metadata decoding, poller skipped-volume recovery, decoder hardening. |
| [`stage-2-make-the-application-exist.md`](archive/plans/stage-2-make-the-application-exist.md) | Implemented | Answered Q4 (ADR-0018); the first runtime and supervision skeleton; bundled site list; configuration persistence (ADR-0019). |
| [`stage-3-compute-layer.md`](archive/plans/stage-3-compute-layer.md) | Implemented | Answered Q8, Q9, Q11, Q17 (ADR-0020, ADR-0021); the compute layer grids every in-scope product per sweep and derives Echo Tops/VIL per volume. |
| [`stage-4-first-pixels.md`](archive/plans/stage-4-first-pixels.md) | Implemented | Added ADR-0022, ADR-0023, ADR-0024; the winit/wgpu/egui render loop, pan/zoom, product and sweep switching, cursor readout, legend and status bar. |
| [`stage-5-map-underlays.md`](archive/plans/stage-5-map-underlays.md) | Implemented | Implemented ADR-0025, ADR-0028, ADR-0029 (the baked overlay bundle, city labels, road simplification) and ADR-0026's `Bucket` enum. |
| [`render-adapter-selection.md`](archive/plans/render-adapter-selection.md) | Implemented | GPU adapter selection (ADR-0024), verified on the reproducing hybrid-GPU machine. |
| [`stage-6a-time-handling.md`](archive/plans/stage-6a-time-handling.md) | Implemented in part (A–D1; D2–D4 not started) | Parent plan for Stage 6a: stale data and the wrap (A), history retention (B), timeline controls (C), and reach beyond the live stream (D). |
| [`stage-6a-part-a-stale-data.md`](archive/plans/stage-6a-part-a-stale-data.md) | Implemented | Wrap-aware volume selection (`ingest::volume_seq`), a self-healing poller, and the scan-age readout. |
| [`stage-6a-part-b-retain-history.md`](archive/plans/stage-6a-part-b-retain-history.md) | Implemented | Volume history retention (ADR-0030): `state::history`, the `history.*` config keys, and GPU residency in `render::radar`. |
| [`stage-6a-checkpoint.md`](archive/plans/stage-6a-checkpoint.md) | Superseded | Audit after Stage 6a Parts A–B: documentation drift (CK-01–CK-15), the cleanup steps, and the decisions Part C had to make. |
| [`stage-6a-part-c-timeline.md`](archive/plans/stage-6a-part-c-timeline.md) | Implemented | The timeline (ADR-0031, FR-TL-1 to FR-TL-10): `compute::cut`, `render::timeline`, the scrubber and mode badge, the focus-frame residency rule, and the `timeline.*` config keys. |
| [`dependency-inventory.md`](archive/dependency-inventory.md) | Point-in-time audit | The dependency graph against `PHILOSOPHY.md`, as of `74a1065` (2026-07-29). |
| [`documentation-inventory.md`](archive/documentation-inventory.md) | Point-in-time audit | This documentation set against the code, as of `d46042c` (2026-07-30). |
| [`project-inventory.md`](archive/project-inventory.md) | Point-in-time audit | The project against the v1.0 scope boundary, as of `668b1ca` (2026-07-30). |
