# Requirements

*This document defines what Radar Workstation must do, what it must not do, and what
the v1.0 scope boundary is. It sits between [PHILOSOPHY.md](PHILOSOPHY.md) (the principles
that govern decisions) and the architecture documents (the implementation that satisfies
these requirements). Requirements here are derived from and consistent with all accepted
ADRs and architecture documents. Where a requirement remains open pending a design
decision, it is marked **[OPEN — Qn]** with a reference to the relevant question in
[open-questions.md](open-questions.md).*

---

## 1. Scope

Radar Workstation is a single-site NEXRAD Level II radar analysis application for
Linux. Each running instance monitors one radar site, maintains its own independent
data pipeline, and renders to its own window. There is no server component, no
background daemon, no shared state between instances, and no network connection beyond
those the user explicitly configures.

The primary reference application is GR2Analyst (Windows-only, commercial). This is
the standard against which professional usability is measured.

---

## 2. Functional Requirements

### 2.1 Data Acquisition

**FR-DA-1.** The application must fetch NEXRAD Level II data from the real-time chunk
stream (`s3://unidata-nexrad-level2-chunks`) via HTTPS, per ADR-0011. No authentication,
API key, or AWS SDK is required — access uses the `ListObjectsV2` REST API and plain
HTTP GET. Assembled volume files (`s3://unidata-nexrad-level2`) are retained as a
secondary source for historical playback, testing, and chunk-stream fallback.

**FR-DA-2.** The application must poll the chunk bucket listing for new chunk keys on
a configurable interval (implementation default: 5 seconds). Polling must not block the
render loop or UI.

**FR-DA-3.** On launch, the application must begin consuming the live chunk stream for
the selected site and display each sweep as it completes — per the partial-scan
rendering goal in ADR-0012 — rather than waiting for a complete volume before first
render.

**FR-DA-4.** On site change, the application must immediately cancel the current polling
task, clear site-specific state, and begin fetching the most recent scan for the new
site. The user must see the new site's data within the time target defined in Section 5.1.

**FR-DA-5.** Network failures during polling must be handled gracefully. The last
successfully fetched scan must remain displayed. The status bar must indicate the error
condition and the age of the displayed data.

**FR-DA-6.** **[DEFERRED — post-v1.0, ADR-0027]** The application must fetch map imagery
tiles via HTTPS from the configured XYZ tile provider. Tile fetching must not block the
render loop — missing tiles render as transparent until delivered.

<!-- corrected 2026-08-28 (ADR-0026, resolving Q16): this requirement previously carried
an [OPEN — Q16] marker and the note that it was "currently unimplementable against the
accepted ADR set." It is now implementable. `crates/tile-fetch` (`TileClient`) fetches
from the user-configured host over the shared `http-ingest` engine; `crates/s3-fetch`
keeps the radar path's allowlist, strengthened from a string match to a `Bucket` enum.
HTTPS only, no redirects ever, `ETag`/`If-None-Match` for cache revalidation, N=4
independent fetch workers. -->

<!-- deferred 2026-08-28 (ADR-0027, resolving Q18): the tile subsystem is out of v1.0.
This requirement is unchanged and unsuperseded; it is simply not in the v1.0 scope
boundary. No tile-fetching code exists and none is stubbed (ADR-0027 §3). The transport
design (ADR-0026) and the codec answer (ADR-0027 §2) are both recorded for when it
returns. -->

**FR-DA-7.** **[DEFERRED — post-v1.0, ADR-0034]** The application must fetch placefile
data via HTTP or HTTPS from user-configured URLs, on a per-placefile polling interval.
<!-- deferred 2026-11-27 ([ADR-0034](adr/0034-placefiles-deferred.md)): placefiles are out
of v1.0, with the same treatment ADR-0027 gave tiles. The text is unchanged and
unsuperseded. Surface observations, the content operators most used placefiles for, come
from one fixed source instead (§2.6, ADR-0035). -->

**FR-DA-8.** **[OPEN — Q14]** Fallback data source behavior: ADR-0011 establishes
assembled volume files (`unidata-nexrad-level2`) as a secondary source if the chunk
stream is unavailable, but the failover logic itself — detecting chunk-stream
unavailability, switching over, and recovering back to the chunk stream — is
unresolved. Whether a further fallback beyond Unidata's AWS infrastructure (e.g., Iowa
State Mesonet) is warranted is also unresolved.

**FR-DA-9.** The application must assemble the incoming chunk stream into `VolumeScan`s
using the volume assembly state machine defined in ADR-0012, including explicit
handling of missing `-S`, `-I`, and `-E` chunks, permanent discard of late-arriving
radials for already-closed sweeps, and a watchdog timeout for stalled volumes.

**FR-DA-10.** The application must retain the most recently completed volumes in
memory, bounded by an operator-configurable frame count (`history.frames`) and byte
budget (`history.budget_mb`), and must report when the byte budget rather than the
frame count is the binding constraint (resolved 2026-09-04, Q25 — see
[ADR-0030](adr/0030-volume-history-retention.md)). The timeline that consumes this
retained history is FR-TL-1 to FR-TL-10 (§2.11, Stage 6a Part C,
[ADR-0031](adr/0031-timeline-semantics.md)).

**FR-DA-11.** On launch, after the live volume has been fetched, the application must
backfill the history ring with the volumes behind it from the chunk bucket, newest
first, up to `history.frames − 1` volumes and stopping early at `history.budget_mb`.
Backfill must not delay the live volume or displace it as the newest frame, must be
cancellable, must show its progress in the status bar, and must report why it
stopped. It uses a second connection to the same bucket, disclosed in
[ADR-0033](adr/0033-launch-backfill.md) and `QUICK-START.md`, and
`history.backfill = false` turns it off.

---

### 2.2 NEXRAD Decoding

**FR-ND-1.** The decoder must parse NEXRAD Level II archive format files (WSR-88D),
bzip2 compressed, into an internal `VolumeScan` representation.

**FR-ND-2.** The decoder must support the Message 31 format, which is the only format
produced by the real-time chunk stream (ADR-0011) and by modern assembled volume files.
Legacy per-radial (Message 1, pre-2008 archives) support is explicitly out of scope —
see Section 6.

**FR-ND-3.** The decoder must support both standard-resolution and super-resolution
scan variants.

**FR-ND-4.** The decoder must extract all available moment data: reflectivity, velocity,
spectrum width, and dual-pol moments (ZDR, CC, KDP) where present in the scan.

**FR-ND-5.** All decoded moment values must be expressed in calibrated physical units:
dBZ for reflectivity, m/s for velocity, dB for ZDR and KDP, dimensionless for CC.

**FR-ND-6.** The decoder must return typed errors for all failure modes: truncated
files, corrupt headers, decompression failures, and unsupported format versions. It
must never panic on malformed input.

**FR-ND-7.** A decode failure must not crash or freeze the application. The most
recently successfully decoded scan must remain displayed, and the error must be surfaced
in the status bar.

**FR-ND-8.** The decoder is a separate library crate (`nexrad-decoder`) with its own
test suite. The test suite must exercise: known-good files from the NCEI archive
(multiple sites, scan modes, and eras), corrupt and truncated input, dual-pol and
non-dual-pol variants, and both resolution variants.

---

### 2.3 Radar Products

**FR-RP-1.** The application must display the following base products for all available
elevation sweeps:
- Base reflectivity
- Base velocity
- Spectrum width

**FR-RP-2.** The application must derive and display the following products from the
decoded volume scan:
- Echo Tops (derived from multi-sweep reflectivity)
- VIL — Vertically Integrated Liquid (derived from reflectivity)

**FR-RP-3.** Dual-pol products: **ZDR (differential reflectivity) and CC (correlation
coefficient) are in the v1.0 product set** — resolved 2026-08-05 (Q8, Stage 3, S3-b).
Both are decoded (FR-ND-4) and gridded/coloured identically to the base products
(`compute::grid`, ADR-0020). **KDP, PHI, and CFP remain deferred**: KDP requires a real
filtering algorithm (differentiating PHI over range), not a free moment; PHI and CFP are
diagnostic quantities a general operator rarely reads directly.

**FR-RP-4.** Storm-relative velocity: requires a storm motion vector input mechanism
that does not exist before Stage 4's UI. Deferred (Q8, Stage 3, S3-b) — not blocked on
further design work, just sequenced after the UI that would feed it.

**FR-RP-5.** Velocity dealiasing: **deferred, with both fold conditions made legible
instead** — resolved 2026-08-05 (Q9, Stage 3, S3-e). Range folding (ICD raw value 1)
renders with its own palette entry (`RF:`), distinct from no-echo. Velocity aliasing is
bounded by the sweep's Nyquist velocity, carried onto `SweepGrid::nyquist_velocity_mps`
for a future status bar/legend to state the fold limit. A dealiasing algorithm that
unfolds wrongly during a warning shows a couplet that is not there; a visible fold with
the Nyquist stated is read correctly instead. Documented as a known limitation.

**FR-RP-6.** **Amended 2026-08-05 (ADR-0020, Stage 3, S3-a).** All products must be
pre-computed by the compute layer before reaching the render loop, as a single-channel
8-bit grid of quantised moment values (`compute::grid::SweepGrid`) plus a 256-entry
palette lookup table (`compute::palette::ColorLut`) — not pre-coloured RGBA textures as
originally stated. The render loop performs one LUT lookup per pixel in the fragment
shader; it must not perform per-gate colour arithmetic or product derivation. See
ADR-0020 for the memory arithmetic (RGBA for the full seven-moment set exceeds the
128 MB GPU budget in §4.1; R8+LUT does not) and why this still satisfies this
requirement's intent — the render loop performs no per-frame colour mapping either way.

**FR-RP-7.** Switching between products or elevation sweeps must not require re-fetching
or re-computing data. Product and sweep switches are GPU state changes only.

---

### 2.4 Display and Rendering

**FR-DR-1.** All geospatial content must be rendered in azimuthal equidistant projection
centered on the active radar site. This is the projection that preserves distance and
direction from the site — the correct reference frame for single-site radar interpretation.

**FR-DR-2.** The coordinate transform pipeline is:
- NEXRAD polar coordinates (range, azimuth) → Cartesian (km from site)
- Geographic coordinates (WGS84) → Azimuthal equidistant (km from site)
- Both → Screen pixels (zoom + pan transform)

**FR-DR-3.** Geospatial layers must be composited back-to-front in this order:
1. Background (solid dark color)
2. Terrain imagery tiles (optional, toggleable)
3. Radar data (active product texture, alpha-composited)
4. County boundaries (always visible)
5. State and country boundaries (always visible)
6. Major highways (toggleable)
7. Surface observation station plots (toggleable; ADR-0035)
8. Radar site markers
9. City labels (zoom-dependent)
10. UI chrome (egui, drawn last on top of all geospatial content)
<!-- amended 2026-11-24 ([ADR-0032](adr/0032-map-vectors-over-radar.md)): the vector map
layers moved above the radar image. Before, counties/states/highways were layers 3–5 and
radar was layer 6, so any echo hid the boundaries inside it. Layers 7–10 are unchanged;
tiles, a fill rather than a line, stay under the radar. --> <!-- amended 2026-11-27
([ADR-0034](adr/0034-placefiles-deferred.md), [ADR-0035](adr/0035-surface-observations.md)):
layer 7 was placefile overlays, now deferred; it is the station plots, drawn as egui shapes
in the label painter before the labels. -->

**FR-DR-4.** Radar data below the minimum displayable threshold must render as fully
transparent, allowing map layers below to show through.

**FR-DR-5.** The steady-state render loop must target 60 fps. New scan arrivals must
not cause a perceptible frame rate drop.

**FR-DR-6.** The application must display a loading indicator when waiting for the
first scan after launch or site change.

**FR-DR-7.** The status bar must display: active site identifier, active product and
sweep, scan timestamp, polling status, and any active error conditions.

---

### 2.5 Map Underlays

**FR-MU-1.** County boundaries, state and country boundaries, and major highways must be
derived from Natural Earth and Census TIGER/Line data and bundled with the binary. These
require no network connection and must be available immediately at startup. <!-- amended
2026-08-28 (ADR-0025, resolving Q15): the shipped form is a flat baked bundle
(`include_bytes!`), not shapefiles parsed at startup — no shapefile or DBF parser is in
the production graph. Counties come from Natural Earth 10m rather than TIGER (TIGER
county geometry carries far more vertices than a 230 km PPI resolves); TIGER supplies
Primary Roads only. --> <!-- amended 2026-09-02
([ADR-0029](adr/0029-primary-roads-simplification.md), resolving Q20): the TIGER Primary
Roads layer is simplified at bake time (Douglas–Peucker, ε = 30 m) — 30 m is half a pixel
at `view::MIN_M_PER_PX` and 8.3× finer than a 250 m radar gate, against a source carrying a
vertex every 87.7 m. "Bundled with the binary" and "available immediately at startup" are
unchanged. Stated coverage limit: TIGER is a United States product, so 13 of the 163
bundled sites — the five overseas DoD sites, roadless interior Alaska, outer Hawaii — draw
no highways at all. Layer 6 (layer 5 before ADR-0032) is toggleable and every other overlay layer is global, so those
sites degrade rather than break; no non-public-domain global road source is adopted to
close the gap. -->

**FR-MU-2.** All vector overlay geometry must be projected into azimuthal equidistant
coordinates once, at site load, and uploaded to the GPU as static geometry. The GPU
receives already-projected geometry — no projection happens per frame. <!-- amended
2026-08-28 (ADR-0025, resolving Q15): this previously said "pre-projected at load time"
with build-time pre-projection as an open alternative. Build-time projection is
impossible — azimuthal equidistant is centred on the active site, and the site is a
runtime choice (FR-SS-2) — so the bundle ships geographic coordinates and the projection
happens per site change (~13 ms measured). The per-frame guarantee is unchanged. -->

**FR-MU-3.** NEXRAD site locations must be sourced from a bundled site list derived
from the NOAA site registry. No network connection is required to populate the site
list.

**FR-MU-4.** **[DEFERRED — post-v1.0, ADR-0027]** The default map imagery tile provider
must be the USGS National Map (publicly accessible, no authentication). The tile provider
URL must be user-configurable to any XYZ-scheme HTTPS tile source.

<!-- corrected 2026-08-28 (ADR-0026, resolving Q16): [OPEN — Q16] marker removed; see
FR-DA-6. Two clarifications the ADR adds. (1) "no authentication" is now enforced in
code, not merely a property of the default provider — `TileClient` sends no
`Authorization` header and no API key, and a keyed provider reopens ADR-0026. (2) "any
XYZ-scheme HTTPS tile source" excludes any provider that requires redirect following;
redirects are permanently rejected, because following one means connecting to a host
chosen by a remote server rather than by the user (BC-1). A non-443 port is permitted. -->

**FR-MU-5.** **[DEFERRED — post-v1.0, ADR-0027]** Fetched map tiles must be cached to
disk using an LRU eviction policy. The cache must be stored in the XDG cache directory by
default. Maximum cache size and whether it is configurable return with the subsystem
(Q7, closed by deferral).

**FR-MU-6.** **[DEFERRED — post-v1.0, ADR-0027]** Each running instance maintains its own
independent tile cache. Whether instances may optionally share a single cache returns
with the subsystem (Q5,
closed by deferral — with no tile cache in v1.0 there is no candidate shared resource, and
BC-4 already requires that instances never communicate).

**FR-MU-7.** City labels (compositing layer 9) must be drawn from bundled label data,
selected by a screen-space declutter pass so that labels never overlap each other or the
UI chrome. No network connection is required. <!-- added 2026-08-30
([ADR-0028](adr/0028-city-labels.md), resolving Q19). City labels previously appeared
only in FR-DR-3's compositing list and in rendering.md's layer table, with no functional
requirement and — until ADR-0028 — no data source at all. -->

The v1.0 source is Natural Earth 10m `populated_places`: public domain, global, ~27 KiB
of bundle. It is **explicitly provisional and known-sparse** — 19 labels inside a KDOX
230 km PPI and 2 inside 100 km, measured. v1.0 names major population centres, not every
settlement; that is the design, not a defect. The runtime representation is
source-agnostic by construction (`{ lon, lat, rank, name }`, with `rank` normalised at
bake time), so adopting a denser source is a bundle regeneration rather than a redesign.
The declutter pass is render-loop owned and never enters `AppState` (ADR-0018); FR-NI-4's
spatial-stability guarantee covers label selection as it covers the view transform.

---

### 2.6 Surface Observations

<!-- amended 2026-11-27 ([ADR-0034](adr/0034-placefiles-deferred.md),
[ADR-0035](adr/0035-surface-observations.md), resolving Q26): this section was
"Placefiles". FR-PF-1…6 are deferred and kept below. FR-SO-1…6 replace them for v1.0. -->

**FR-SO-1.** When `obs.enabled` is set, the application must fetch METAR reports for the
stations in its station table within 460 km of the active site from the Aviation Weather
Center (`aviationweather.gov`) over HTTPS, at a fixed five-minute interval. Redirects are
not followed. No other observation source is contacted
([ADR-0035](adr/0035-surface-observations.md)).

**FR-SO-2.** METAR reports must be decoded by the application's own decoder. Unrecognised
groups are skipped and counted, never fatal.

**FR-SO-3.** Station positions must come from a station table built into the application,
merged with an optional user station file in the XDG data directory. The user file can
add, replace and remove stations, or replace the built-in table. A malformed user file
must not prevent startup. No network connection is used to populate the table.

**FR-SO-4.** Each station must display the report current at the displayed time: the
newest report at or before that time, no older than 90 minutes. That is wall-clock time
when live and the displayed volume's time otherwise.

**FR-SO-5.** Observation fetch failures must not crash or freeze the application. The
last good reports remain displayed and the failure is surfaced in the status bar.

**FR-SO-6.** Observations must be drawn as station plots (sky cover, wind barb relative
to true north at the station, temperature, dewpoint, weather, sea-level pressure), with
screen-space decluttering, and must be toggleable.

#### Placefiles — deferred post-v1.0 ([ADR-0034](adr/0034-placefiles-deferred.md))

**FR-PF-1.** **[DEFERRED — post-v1.0, ADR-0034]** The application must support the
GRLevelX placefile format for user-supplied overlays.

**FR-PF-2.** **[DEFERRED — post-v1.0, ADR-0034]** The application must support
user-configuration of one or more placefile URLs, each with an independent polling
interval.

**FR-PF-3.** **[DEFERRED — post-v1.0, ADR-0034]** The minimum required placefile geometry
types for v1.0 are: polygons (warning outlines), polylines (storm tracks), icons (point
markers), and text labels.

**FR-PF-4.** **[DEFERRED — post-v1.0, ADR-0034]** Full GRLevelX placefile feature scope.
The minimum viable subset (FR-PF-3) covers the most widely used placefiles. Additional
features (HSV color blending, threshold conditions, etc.) may be deferred. <!-- was
[OPEN — Q6]; Q6 closed 2026-11-27 as deferred with the feature (ADR-0034). -->

**FR-PF-5.** **[DEFERRED — post-v1.0, ADR-0034]** Placefile fetch failures must not crash
or freeze the application. The last successfully parsed placefile content must remain
displayed. The error must be surfaced in the status bar.

**FR-PF-6.** **[DEFERRED — post-v1.0, ADR-0034]** Placefiles must be rendered in
user-configured order. The user must be able to toggle individual placefiles on and off.

---

### 2.7 Site Selection

**FR-SS-1.** The application must support all operational NWS WSR-88D sites. The site
list is bundled with the binary; no network connection is required to enumerate sites.

**FR-SS-2.** The user must be able to change the active site at runtime without
restarting the application.

**FR-SS-3.** Radar site markers on the map must be clickable for site selection.

---

### 2.8 Navigation and Interaction

**FR-NI-1.** The user must be able to pan the map view using mouse drag and keyboard
input.

**FR-NI-2.** The user must be able to zoom using mouse wheel and keyboard input.

**FR-NI-3.** The user must be able to switch the active product and active elevation
sweep via keyboard input without requiring mouse interaction.

**FR-NI-4.** Pan and zoom state must be preserved across: new scan arrival, product
and sweep changes, surface observation updates, and window resize. The view must never reset or
jump due to a data event. The user's spatial context is inviolable.

---

### 2.9 Color Tables

**FR-CT-1.** **Resolved 2026-08-05 (Q11, Stage 3, S3-c).** A documented subset of the
GRLevelX `.pal` format (`compute::palette::parse`), giving access to the existing
community palette ecosystem this requirement was written to reach. Full directive table
and a recorded verification gap (not yet cross-checked against real, currently
circulating community files) in
[ADR-0021](adr/0021-colour-table-format.md).

**FR-CT-2.** Default color tables for all supported products must be bundled with the
application. The application must be usable with correct color mapping immediately
after installation, without requiring the user to supply palettes.

**FR-CT-3.** User-supplied color tables must be stored in the XDG config or data
directory. The application must load them at startup without requiring a restart after
installation.

---

### 2.10 Configuration Persistence

**FR-CP-1.** User configuration (active site, color table selections, surface
observation settings, tile provider URL, toggleable layer states) must persist across
application restarts. <!-- amended 2026-09-02 (Stage 5, `docs/archive/plans/stage-5-map-underlays.md`):
"toggleable layer states" is now realized — `view.highways` (layer 6 since ADR-0032) and `view.reference`
(range rings/spokes) round-trip through `config::load`/`save`, the same line-preserving,
atomic, one-key-per-line pattern `view.product` already used. --> <!-- amended 2026-11-27
([ADR-0035](adr/0035-surface-observations.md)): "placefile URLs and polling intervals" became
"surface observation settings" — `obs.enabled` and `obs.temperature_unit` (read-only) and
`view.obs` (written back). -->

**FR-CP-2.** Configuration must be stored in a plain-text, human-readable format in
the XDG config directory. The user must be able to edit configuration directly without
a separate configuration tool.

**FR-CP-3.** The application must start successfully with a missing or corrupt
configuration file, applying defaults. It must not crash on malformed configuration.

---

### 2.11 Timeline

Added 2026-11-22 (Stage 6a Part C, `docs/archive/plans/stage-6a-part-c-timeline.md`). The
operator-visible time axis over the volumes FR-DA-10 retains. Semantics:
[ADR-0031](adr/0031-timeline-semantics.md).

**FR-TL-1.** The display has three modes: Live (the default at every launch, never
persisted), Paused on a frame, and Playing.

**FR-TL-2.** A non-live position shows only data its own volume scanned. Nothing is
carried from another volume.

**FR-TL-3.** The tilt selection is a commanded elevation angle. A frame without it
shows no radar data, says so, and is skipped by step and play.

**FR-TL-4.** The operator can step back and forward one frame. Stepping forward past
the newest frame returns to Live, and one key returns to Live.

**FR-TL-5.** Play/pause loops the newest N retained frames. N, the frame interval and
the end dwell are configurable, and N is adjustable from the keyboard.

**FR-TL-6.** The mode is always visible. When not Live, the displayed volume's full UTC
time and its offset behind live are shown.

**FR-TL-7.** Live-feed age stays visible in every mode, and its stale alert depends only
on the live feed.

**FR-TL-8.** If the paused frame is evicted, the display moves to the oldest retained
frame and says so.

**FR-TL-9.** Playback performs no texture uploads once resident. A non-playing instance
adds no redraws.

**FR-TL-10.** Product and tilt switches while paused upload nothing for the paused
frame.

---

## 3. Behavioral Constraints

These are things the application must never do, under any circumstances. They are
derived from the security and instrument principles in [PHILOSOPHY.md](PHILOSOPHY.md)
and are non-negotiable.

**BC-1.** The application must never initiate a network connection that the user has
not explicitly configured. The only permitted connections are: NEXRAD data polling
(to the configured source), and surface observation fetching (to `aviationweather.gov`,
only when `obs.enabled` is set, [ADR-0035](adr/0035-surface-observations.md)). Nothing
else. Map tile fetching (FR-DA-6, ADR-0027) and placefile fetching (FR-DA-7, ADR-0034) are
deferred post-v1.0 and open no connection in v1.0. Launch backfill (FR-DA-11,
[ADR-0033](adr/0033-launch-backfill.md)) is NEXRAD data fetching from the configured
source: a second, disclosed connection to the same bucket while it runs, which
`history.backfill = false` removes. <!-- amended 2026-11-27 (ADR-0034, ADR-0035): the
tile and placefile clauses are marked deferred, and the one observation host is added
behind its default-off key. The request it sends names the stations around the site,
which shows the destination no more than the S3 key already shows the bucket. -->

**BC-2.** The application must never transmit telemetry, usage data, crash reports,
or any diagnostic information to any external server.

**BC-3.** The application must never require elevated privileges (root, sudo, setuid,
or capability bits) for installation, launch, or operation.

**BC-4.** Running instances must never communicate with each other. Each instance is
fully independent.

**BC-5.** The application must never write to any location outside its designated
directories: the XDG config directory (configuration), the XDG cache directory (tile
cache), and the XDG data directory (user palettes). It must not write to system
directories.

**BC-6.** The application must never crash on malformed, corrupt, truncated, or
unexpected NEXRAD data. All decode paths must return typed errors and be handled.

**BC-7.** The render loop must never initiate a network request, perform NEXRAD
decoding, or compute derived products. It reads shared state, uploads textures when
state changes, and draws. Nothing else.

**BC-8.** The application must never install or run a background service or daemon.
It runs as a normal user process and exits cleanly when the window is closed.

**BC-9.** The application must never use undocumented or unsafe memory operations
except where strictly necessary for FFI or hardware interaction, and any such use
must be isolated, documented, and justified.

---

## 4. Non-Functional Requirements

### 4.1 Performance

These are design targets. They must be validated during development, not assumed.

| Metric | Target |
|---|---|
| Frame rate (steady state) | 60 fps |
| Frame rate impact of new scan arrival | No perceptible drop |
| Time to first render after launch | < 2 seconds |
| Time to display after site change | < 5 seconds on a normal network connection |
| Memory per instance, history disabled (`history.budget_mb = 0`) | < 200 MB (the Stage 5 footprint) |
| Memory per instance, default history retention | < 200 MB + `history.budget_mb` (see ADR-0030, ADR-0037) |
| GPU memory per instance | < 128 MB |
| Multiple simultaneous instances | No meaningful resource contention |

<!-- amended 2026-09-04 (ADR-0030, resolving Q25): a single "< 200 MB" row could not
survive volume history retention (~30-40 MB per retained volume, measured) without either
disabling the feature or silently exceeding the target. The target is restated rather
than exceeded — see ADR-0030 §"Decision" 5 for the measured frame sizes and the chosen
default (`history.frames = 12`, `history.budget_mb = 320`). -->

<!-- amended 2026-12-13 (ADR-0037): the default `history.budget_mb` is 512, so the
default-history row evaluates to < 712 MB per instance, about 2.8 GB at four instances.
The 320 default held only 8–11 frames on the measured VCPs, short of the 12 that
`history.frames` asks for. -->

**NFR-P-1.** Multiple simultaneous instances — each monitoring a different radar site
— must be a supported and well-tested use case. Resource usage must scale approximately
linearly with instance count. An operator running four instances must not experience
degraded performance relative to running one.

<!-- erratum 2026-09-04 (ADR-0030): "resource usage scales linearly with instance count"
now has an operator-set term in it — `history.budget_mb` per instance — rather than being
a fixed per-instance constant. It still scales linearly (N instances at the same policy
cost N times one instance's footprint), and `history.budget_mb = 0` is the documented way
back to exactly the Stage 5 per-instance footprint this requirement originally assumed. -->

---

### 4.2 Stability

**NFR-ST-1.** The application must not crash on any reachable error path: network
failures, corrupt or malformed data files, unexpected format variants, tile fetch
failures, METAR or station-file decode errors, or configuration errors.

**NFR-ST-2.** Panics are not acceptable on any code path that handles external data
(network responses, decoded files, configuration input). All `unwrap()` and `expect()`
calls on untrusted data are defects.

**NFR-ST-3.** All error conditions must surface to the user via the status bar. Silent
failures are not acceptable.

**NFR-ST-4.** The application must handle long-running operation gracefully: no memory
leaks over multi-hour sessions monitoring an active event.

---

### 4.3 Security

**NFR-SEC-1.** All network connections must use HTTPS. Plain HTTP is not permitted
for data fetching.

**NFR-SEC-2.** The dependency tree must be kept minimal. Each dependency is maintenance
surface and must be justified by necessity. Transitive dependencies are included in
this evaluation.

**NFR-SEC-3.** The dependency tree must pass `cargo audit` with no known vulnerabilities.
This must be enforced in CI.

**NFR-SEC-4.** Builds must be reproducible. The same source and dependency lock file
must produce a byte-identical binary, supporting independent verification.

**NFR-SEC-5.** No `unsafe` Rust may be introduced without a code comment explaining
why it is necessary and why it is sound. All unsafe blocks are subject to heightened
review.

**NFR-SEC-6.** The application must be approvable by security administrators in
government, corporate, and defense environments. Minimal privilege, no undisclosed
connections, no telemetry, and a fully auditable dependency tree are the basis for
that approval.

---

### 4.4 Usability

**NFR-UX-1.** The application must be operable entirely by keyboard for all primary
workflows: site selection, product switching, sweep switching, and navigation. Mouse
is supplementary, not required.

**NFR-UX-2.** The interface must be spatially stable. The user's view position must
never reset, jump, or reflow due to any data event. An operator who has spent time
positioning their view on an area of interest must not lose that context.

**NFR-UX-3.** The application must be usable at the skill level of an experienced
radar operator without documentation. Controls must follow established conventions
from reference applications in the domain.

**NFR-UX-4.** Startup time must not require the user to wait before the application
is responsive. The window must appear and the interface must be interactive before
the first scan has finished loading.

---

## 5. Platform

**PL-1.** The target platform is Linux. Windows and macOS are explicitly out of scope.

**PL-2.** The application must be a native compiled binary. No Electron wrapper, no
web runtime, no JVM or interpreter.

**PL-3.** **[OPEN — Q12]** The distribution mechanism is unresolved. Candidate options
are: AppImage (broadest compatibility), Flatpak (sandboxed desktop), native packages
(deb/rpm), or direct binary download. AppImage is the lowest-friction starting point.
Flatpak's security sandbox has implications for the government-approval use case that
must be evaluated.

**PL-4.** **[OPEN — Q13]** Minimum system requirements are unresolved. Must define:
minimum Linux kernel version, GPU requirements (Vulkan support required; OpenGL fallback
via wgpu's GL backend for older hardware?), minimum RAM, and minimum CPU. Headless
servers and software rendering are explicitly not supported — this must be documented
clearly.

---

## 6. v1.0 Scope Boundary

This section defines what is in and out of scope for the first public release. It is
the authoritative definition of "done" for v1.0.

### In Scope

- Single-site NEXRAD Level II analysis for all operational WSR-88D sites
- Base products: reflectivity, velocity, spectrum width (all sweeps)
- Dual-pol products: ZDR, CC (resolved 2026-08-05, Q8 — see FR-RP-3)
- Derived products: Echo Tops, VIL
- Full sweep set access and sweep switching
- Bundled vector map overlays: counties, states, country boundaries, major highways
  (resolved 2026-08-28, Q15 — build-time baked bundle, see FR-MU-1/FR-MU-2 and ADR-0025)
- Bundled city labels with screen-space decluttering (resolved 2026-08-30, Q19 — Natural
  Earth 10m `populated_places`, provisional and known-sparse; see FR-MU-7 and
  [ADR-0028](adr/0028-city-labels.md))
- Surface observations from METAR (fixed AWC source, opt-in), with a user-extensible
  station table (resolved 2026-11-27, Q26 — see §2.6 and
  [ADR-0035](adr/0035-surface-observations.md))
- Keyboard-driven product, sweep, and navigation controls
- Bundled default color tables for all in-scope products
- User-supplied color table support (resolved 2026-08-05, Q11 — GRLevelX `.pal` subset,
  see FR-CT-1)
- Configuration persistence across restarts
- Multiple simultaneous independent instances
- Volume history retention over the live chunk stream (resolved 2026-09-04, Q25 —
  see FR-DA-10 and [ADR-0030](adr/0030-volume-history-retention.md))
- Timeline over the retained live history (FR-TL-*): live / paused / playing, step,
  loop length, an unmissable LIVE / NOT-LIVE state (Stage 6a Part C, see §2.11 and
  [ADR-0031](adr/0031-timeline-semantics.md))
- Launch backfill of the history ring from the chunk bucket (Stage 6a Part D1, resolved
  2026-11-25 — see FR-DA-11 and [ADR-0033](adr/0033-launch-backfill.md)), so the loop is
  populated at launch instead of after 40–60 minutes

### Explicitly Deferred (Post-v1.0)

- Pluggable XYZ map imagery tile provider (USGS default) and the on-disk tile cache
  (deferred 2026-08-28, Q18 — see FR-DA-6, FR-MU-4/5/6 and
  [ADR-0027](adr/0027-tile-image-decoding.md)). v1.0 ships a **vector-only basemap**:
  counties, states, coastline, and primary roads from the ADR-0025 bundle, with
  compositing layer 2 unpopulated. ADR-0007 and ADR-0026 stand as written, unimplemented.
- A denser city-label source than Natural Earth 10m (resolved 2026-08-30, Q19 — the
  candidates and their costs are measured and recorded in
  [ADR-0028](adr/0028-city-labels.md); the swap is a bundle regeneration, not a redesign)
- KDP, PHI, CFP in the display pipeline (Q8 — see FR-RP-3; ZDR/CC are in scope)
- Storm-relative velocity (Q8 — see FR-RP-4)
- Velocity dealiasing (Q9 — see FR-RP-5; resolved as deferred, with fold indicators)
- GRLevelX placefiles, in any form (deferred 2026-11-27 — see FR-DA-7, FR-PF-1…6 and
  [ADR-0034](adr/0034-placefiles-deferred.md); Q6 and Q21–Q24 closed with the feature)
- Multi-site display (dual-panel, side-by-side comparison)
- NEXRAD Level III product support
- TDWR site support
- Regional or national radar composites
- Arbitrary-time archive playback — jumping to and rendering a past volume the live
  chunk stream never carried (Stage 6a Part D2–D4; distinct from looping the volumes the
  live stream already retained, which FR-DA-10/ADR-0030 make possible, Stage 6a Part C
  plays back, and D1 backfills at launch, FR-DA-11)
- Windows or macOS support
- Mobile or web interface

### Explicitly Out of Scope (Not a Future Feature)

- Multi-site data fusion or mosaicking (contradicts the single-site instrument principle)
- Plugin or extension system (contradicts the restraint principle)
- Cloud sync or account system (contradicts the security and privacy principles)
- Telemetry or usage analytics (prohibited by BC-2)
- Any network connection not enumerated in BC-1
- Legacy per-radial (Message 1) format support for pre-2008 archives — the real-time
  chunk stream and all modern archived volumes use Message 31 exclusively (FR-ND-2)

---

## 7. Open Requirements

The following requirements are explicitly incomplete pending resolution of open design
questions. Each is linked to the relevant question in
[open-questions.md](open-questions.md). These must be resolved before implementation
of the relevant subsystem begins.

| ID | Requirement | Blocked On |
|---|---|---|
| FR-DA-8 | Fallback NEXRAD data source behavior | Q14 |
| PL-3 | Distribution mechanism | Q12 |
| PL-4 | Minimum system requirements | Q13 |

<!-- corrected 2026-08-28 (ADR-0026): FR-DA-6 and FR-MU-4 were blocked on Q16 (the HTTP
client). Q16 is resolved and both requirements lose their [OPEN] markers above. They were
re-listed here against Q18, raised by ADR-0026: fetching a tile is settled, decoding one
is not, and neither requirement is user-visible until it is.

superseded 2026-08-28 (ADR-0027, resolving Q18): Q18 is closed and Q5 and Q7 with it, so
all four tile rows (FR-DA-6, FR-MU-4, FR-MU-5, FR-MU-6) leave this table. They are not
open requirements pending an answer — they are deferred requirements outside the v1.0
scope boundary, marked [DEFERRED — post-v1.0, ADR-0027] in place above and listed under
§6 Explicitly Deferred. -->

When an open question is resolved, update the corresponding requirement here, remove
the **[OPEN]** marker, and close the question in open-questions.md. If the resolution
is architecturally significant, record it as an ADR.
