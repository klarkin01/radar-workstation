# Radar Workstation, Meteorological

A single-site NEXRAD Level II radar analysis application for Linux, written in Rust.
It is built for people who use radar seriously during active severe weather — storm
chasers, National Weather Service staff, and emergency managers — and it targets the
same use case as [GR2Analyst](https://www.grlevelx.com/) (Windows-only, $250/license).

## What it does

`cargo run --release -- KDOX` opens a window and draws the radar over a map. It polls the
live chunk stream, decodes and assembles volumes, grids every in-scope product for every
sweep and derives Echo Tops/VIL for every completed volume, and draws the selected product
in azimuthal-equidistant projection. The map is county, state/country, coastline and
(toggleable, `H`) primary-road geometry, range rings, every bundled site's marker, and
declutter-selected city/site labels, all from a bundle baked into the binary. Pan and zoom
never lose spatial context. Product and sweep switch as pure GPU state changes. The cursor
reads out range, azimuth, beam height and value, and a status bar surfaces every pipeline
event. A timeline loops, steps and pauses over a bounded history of recent volumes, which
is backfilled from the bucket at launch. With `obs.enabled = true`, surface observation
station plots draw as layer 7. `--headless` runs the terminal state-transition loop
instead (for a server, a container or CI). Keys, CLI and configuration are in
[`QUICK-START.md`](QUICK-START.md).

## Status

This section is the one place project status is kept.

**Built and tested**, all in `crates/`:

- the NEXRAD decoder (`crates/nexrad-decoder`, [ADR-0008](docs/adr/0008-custom-decoder.md));
- the workspace-local HTTP/1.1 client (`crates/http-ingest`,
  [ADR-0014](docs/adr/0014-http-ingest-own-the-boundary.md));
- chunk-stream ingest, wrap-aware across the bucket's 999 → 1 volume counter
  ([ADR-0011](docs/adr/0011-chunk-stream-data-source.md)), and volume assembly
  ([ADR-0012](docs/adr/0012-volume-assembly-state-machine.md));
- the compute layer: gridding, colour tables, Echo Tops/VIL
  ([ADR-0020](docs/adr/0020-product-texture-representation.md),
  [ADR-0021](docs/adr/0021-colour-table-format.md));
- shared application state ([ADR-0018](docs/adr/0018-shared-application-state.md));
- the std-thread pipeline with supervised restart
  ([ADR-0036](docs/adr/0036-std-threads-no-async-runtime.md));
- the winit/wgpu/egui render loop and GPU adapter selection
  ([ADR-0022](docs/adr/0022-render-loop-hosting.md),
  [ADR-0023](docs/adr/0023-radar-sampling-in-screen-space.md),
  [ADR-0024](docs/adr/0024-gpu-adapter-selection.md));
- the baked map bundle, city labels and simplified roads, drawn over the radar
  ([ADR-0025](docs/adr/0025-bundled-overlay-geometry.md),
  [ADR-0028](docs/adr/0028-city-labels.md),
  [ADR-0029](docs/adr/0029-primary-roads-simplification.md),
  [ADR-0032](docs/adr/0032-map-vectors-over-radar.md));
- volume history, the timeline and launch backfill
  ([ADR-0030](docs/adr/0030-volume-history-retention.md),
  [ADR-0031](docs/adr/0031-timeline-semantics.md),
  [ADR-0033](docs/adr/0033-launch-backfill.md),
  [ADR-0037](docs/adr/0037-per-instance-memory-budget.md));
- surface observations from METAR ([ADR-0035](docs/adr/0035-surface-observations.md));
- the bundled WSR-88D site list and configuration persistence
  ([ADR-0019](docs/adr/0019-config-format.md)).

**Next: deferred.**

**Not built:** archive playback (Stage 6a D2–D4), runtime site change (Stage 7), map
imagery tiles (post-v1.0, [ADR-0027](docs/adr/0027-tile-image-decoding.md)) and
placefiles (post-v1.0, [ADR-0034](docs/adr/0034-placefiles-deferred.md)).

For something else you can run today, see `utility/` — `fetch-sample` and
`decode-sample` (fetch and decode real chunk data from S3) and `radar-viz` (render a
decoded scan to a PNG). These are development tools with no stability guarantee, not
part of the product; see [`utility/README.md`](utility/README.md).

## Running it

```
cargo run --release -- KDOX          # open the radar window for site KDOX
cargo run --release -- KDOX --headless   # terminal state-transition loop, no window
```

[`QUICK-START.md`](QUICK-START.md) is the operator guide. It has the keyboard map, what
the status bar shows, and every configuration key. A machine with no display or no
working GPU adapter exits non-zero and tells you to use `--headless`. It never silently
falls back to the terminal loop.

## Build and test

```
cargo build --release
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo deny check
cargo audit
```

The bare `cargo build` / `cargo test` (without `--workspace`) are scoped by
`default-members` to the three production crates (`radar-workstation`,
`nexrad-decoder`, `http-ingest`), excluding the `utility/` dev tools — deliberate,
but worth knowing when a command doesn't touch a file you just changed. `cargo-deny`
and `cargo-audit` are not part of the toolchain and need a one-time install:

```
cargo install --locked cargo-deny --version 0.20.2
cargo install --locked cargo-audit --version 0.22.2
```

## Repository layout

| Path | Contents |
|---|---|
| `crates/radar-workstation` | The application: chunk ingest, S3 polling, volume assembly, compute layer, shared state, the winit/wgpu/egui render loop, the thread runtime (`rt`) and supervision, surface observations, site list, and configuration |
| `crates/nexrad-decoder` | Custom NEXRAD Level II Message 31 decoder, zero third-party dependencies |
| `crates/http-ingest` | Workspace-local HTTP/1.1 client for the S3 buckets and the AWC host only ([ADR-0014](docs/adr/0014-http-ingest-own-the-boundary.md)) |
| `crates/fuzz-support` | Dev-only seeded mutator for parser hardening tests. A `[dev-dependencies]` path dependency only, never in a shipped binary |
| `utility/` | Development-only tools: not part of the product, no stability guarantee — see its own README |
| `docs/` | Design philosophy, requirements, architecture, and ADRs — see [`docs/README.md`](docs/README.md) |

## Documentation map

Start with [`docs/PHILOSOPHY.md`](docs/PHILOSOPHY.md) — it predates and supersedes every
architectural decision in this repository. From there:

- [`docs/REQUIREMENTS.md`](docs/REQUIREMENTS.md) — functional and non-functional requirements
- [`docs/architecture/overview.md`](docs/architecture/overview.md) — technology stack and subsystem overview
- [`docs/adr/`](docs/adr/) — architectural decision records, one per significant technical choice
- [`docs/open-questions.md`](docs/open-questions.md) — design questions still open, and what they block

The full index, including one-line descriptions of every document, is in
[`docs/README.md`](docs/README.md).

## Security posture

- No telemetry, and no network connection the user has not explicitly configured.
- A closed, compile-time destination set (the S3 buckets; the AWC host when
  `obs.enabled`). No client can be pointed at an arbitrary host. The list is in
  [`SECURITY.md`](SECURITY.md).
- Pinned toolchain (`rust-toolchain.toml`) and a tracked `Cargo.lock`.
- `cargo-deny` and `cargo-audit` are gated in CI.
- CI uses no third-party GitHub Actions beyond `checkout`, pinned by commit SHA.
- Memory-safe by construction: `ring` (pulled in transitively for TLS) is the only
  compiled non-Rust code in the production dependency graph. The Stage 4 render stack
  (winit/wgpu/egui) is pure Rust; it loads the platform's Vulkan/GL/Wayland/X11
  libraries at runtime via `dlopen` (`*-dl` binding crates), not by compiling C.

See [`SECURITY.md`](SECURITY.md) for the vulnerability disclosure process and full
threat-model scope.

## License

Apache License, Version 2.0. See [`LICENSE`](LICENSE).
