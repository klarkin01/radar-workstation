# Architecture Overview

*This document describes what the system is made of and how the parts relate. It is the
entry point to the architecture directory. For the principles that govern every decision
made here, see [PHILOSOPHY.md](../PHILOSOPHY.md).*

> **Implementation status:** kept in one place, the root
> [README.md](../../README.md#status).

---

## Project Structure

The repository layout is in the root [README.md](../../README.md#repository-layout), and
the documentation index is [docs/README.md](../README.md).

---

## System Summary

A single-site NEXRAD Level II radar analysis application. Each running instance is
independent — monitoring one radar site, maintaining its own data pipeline, and rendering
to its own window. Multiple instances run simultaneously without shared state or resource
contention. There is no server component, no database, and no background service. The
application starts, runs, and exits cleanly as a normal user process.

---

## Technology Stack

| Concern | Choice | Rationale |
|---|---|---|
| Language | Rust | Memory safety by construction, native performance, no GC, strong concurrency model. See ADR-0001. |
| UI framework | egui | Immediate mode, pure Rust, GPU-accelerated, minimal overhead. Does not need to match OS widget style. See ADR-0002. |
| GPU rendering | wgpu | Cross-platform Vulkan/OpenGL abstraction. Radar data rendered directly to GPU surface, bypassing egui's renderer. |
| Concurrency | std threads through `rt` | Named std threads, blocking `std::net` and synchronous rustls; no async runtime. One thread per live activity: radar polling and, when `obs.enabled`, surface-observation polling (ADR-0035). See ADR-0036, which supersedes ADR-0004. |
| HTTP client | Custom HTTP/1.1 implementation (`crates/http-ingest`) | Workspace-local; no third-party HTTP client. Purpose-built for a closed, compile-time destination set: the two NEXRAD buckets (`S3Client`) and `aviationweather.gov` (`AwcClient`). No public item takes a hostname. See ADR-0014, as amended by ADR-0035. |
| Data parallelism | none yet; rayon deferred pending measurement (ADR-0005 and its errata) | Gridding and derived products run on the pipeline thread that closed the sweep, one job at a time. rayon is the next lever if a future workload crosses the measured trigger. |
| Map vector data | Baked overlay bundle | Natural Earth and Census TIGER/Line geometry plus Natural Earth city labels, baked at build time into a flat blob compiled into the binary. No runtime map API dependency, no shapefile parser. ~6.41 MB of bundle over 727,620 points; primary roads simplified at ε = 30 m, the rest at native density. See ADR-0006, ADR-0025, ADR-0028 and ADR-0029. |
| Map imagery | Pluggable XYZ tile providers | **Deferred to post-v1.0 (ADR-0027).** USGS National Map by default; fetched on demand, cached to disk; optional and toggleable when built. v1.0 ships a vector-only basemap. |
| NEXRAD decoding | Custom implementation | Written against the NCEI Level II format specification. Owned entirely by this project. |

---

## Subsystem Overview

### UI Layer (egui)
Owns the window chrome: the status bar, colour legend, cursor readout, timeline scrubber,
the F1 help overlay, and city, site and station-plot text. There are no menus, toolbars
or site selector; every control is a key (`QUICK-START.md`). egui is drawn **over** the
wgpu output, last in the frame, not as a host for an embedded wgpu panel (ADR-0022). It
never renders radar data.

### Rendering Subsystem (wgpu)
Renders all geospatial content: map underlay, radar data, vector overlays, and surface
observation plots (egui shapes, layer 7). Its passes run before egui's, into the same
surface (ADR-0022). Reads from shared application state every frame. Never blocks on I/O or computation. See
[rendering.md](rendering.md) for detail.

### Data Pipeline
Named std threads poll the NEXRAD chunk stream (ADR-0011), assemble volumes (ADR-0012),
grid them and apply them to shared state, with launch backfill (ADR-0033) and, when
`obs.enabled`, surface observations (ADR-0035) as separately supervised units (ADR-0036).
The threads, their shutdown and their supervision are described in
[data-flow.md](data-flow.md#threads).

### Compute Layer
`crates/radar-workstation/src/compute/`. The pipeline stage between assembly and the
applier: grids every in-scope product on each closed
sweep (reflectivity, velocity, spectrum width, ZDR, CC — `compute::grid`) and derives
Echo Tops/VIL from the accumulating volume's reflectivity grids at volume close
(`compute::derived`). Colour mapping is a 256-entry palette LUT compiled per product
(`compute::palette`, GRLevelX `.pal` format, ADR-0021), not per-gate arithmetic
(ADR-0020). Runs inline on the pipeline thread, not on rayon (ADR-0036). Gridding
measured close to a `memcpy` (1.4 ms/sweep average), well under rayon's justification
threshold; the derived-products pass measured above it, and is the recorded trigger to
revisit (ADR-0005's erratum). Results are written into shared application state by the
same thread. Computation never blocks the render loop, and a live end-to-end test asserts
`IngestStatus` stays `Polling` throughout.

### NEXRAD Decoder
Parses raw NEXRAD Level II archive files into an internal volume scan representation.
Implemented against the NCEI format specification. Treated as an internal library with
its own test suite. The decoder is the foundation — everything else depends on it being
correct.

### Shared Application State
The single source of truth for radar data — **not** user settings or view state, which
the render loop owns outright and never shares (see [ADR-0018](../adr/0018-shared-application-state.md),
Q4's resolution). Holds a bounded ring of the most recently completed volumes, each as
its own gridded sweeps and derived products (Echo Tops/VIL) — not raw radials, released
once gridded (S3-g); not a per-tilt merge, since a retained volume must show only what
that volume actually scanned (Stage 6a Part B,
[ADR-0030](../adr/0030-volume-history-retention.md)). The merged live view Stage 5
displayed is now a read-time fold over that ring. Written by the data pipeline and
compute layer through a narrow apply/report API; read by the rendering subsystem every
frame through a single `snapshot()` call that returns owned data. `Arc<AppState>`
internally holds `RwLock<RadarState>` — one lock, scoped to radar data only, not an
outer lock over the whole application — multiple readers, exclusive writers, no data
races by construction. See [data-flow.md](data-flow.md) for the full structure.

### Basemap Data
Vector overlay geometry — counties, states, country boundaries, coastlines (Natural Earth
10m) and major highways (Census TIGER/Line Primary Roads) — is baked at build time into a
single flat binary bundle compiled into the executable, and projected into azimuthal
equidistant coordinates once per site load (ADR-0025). The same bundle carries **city
labels** (Natural Earth 10m `populated_places`, ~27 KiB) as a label index plus a UTF-8
string table; they are drawn by egui and selected by a screen-space declutter pass rather
than uploaded as GPU geometry (ADR-0028). The label source is deliberately provisional and
known-sparse — 19 labels inside a KDOX 230 km PPI — and the runtime representation is
source-agnostic so a denser source is a bundle regeneration. No shapefile parser, DBF reader, or
tessellator is in the production graph, and nothing is parsed at startup. NEXRAD site
locations are compiled
directly into the binary as a generated `const` Rust table (`crates/radar-workstation/
src/sites_generated.rs`, `crate::sites`) derived from the NOAA site registry — not a
JSON file parsed at startup. See the two ADR-0006 errata. None of this data requires a
network connection.

---

## Layer Rendering Order

The compositing order (FR-DR-3's layers 1–10) is kept in one place,
[rendering.md](rendering.md#layer-rendering-order).

---

## What Each Instance Does Not Do

- No telemetry or callbacks to any external server beyond configured data sources.
- No elevated privileges. Runs entirely as a normal user process.
- No shared state with other running instances.
- No background service or daemon.
- No installation of system files outside the application directory.

---

## Related Documents

- [PHILOSOPHY.md](../PHILOSOPHY.md) — the principles that govern all decisions made here
- [data-flow.md](data-flow.md) — how radar data moves from NOAA to the display
- [rendering.md](rendering.md) — how the GPU render pipeline is structured
- [../adr/](../adr/) — records of significant architectural decisions and their rationale
- [../open-questions.md](../open-questions.md) — unresolved design questions
