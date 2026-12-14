# Data Flow

*How data moves from external sources into the application and through to the display.
For the rendering pipeline specifically, see [rendering.md](rendering.md). For the
principles governing these design choices, see [PHILOSOPHY.md](../PHILOSOPHY.md).*

---

## Overview

Data flows in one direction. External sources are fetched by the data pipeline's
threads, decoded and computed by the compute layer on those same threads, written into
shared application state, and read by the render loop. Nothing flows backward. The render loop never
initiates a fetch. The data pipeline never touches the renderer.

```
External Sources
      │
      ▼
 Data Pipeline (rw-live, rw-backfill / rw-bf-chain, rw-obs)
      │
      ├── NEXRAD Volume Scans
      │         │
      │         ▼
      │   NEXRAD Decoder
      │         │
      │         ▼
      │   Compute Layer (same thread)
      │         │
      │         ▼
      └──────► Shared App State (Arc<AppState>)
                    │
                    ▼
              Render Loop (main thread: wgpu + egui)
                    │
                    ▼
               Display
```

---

## External Data Sources

### NEXRAD Level II — Primary Radar Data
- **Source:** Real-time chunk stream, `s3://unidata-nexrad-level2-chunks` — the primary
  source per ADR-0011. Assembled volume files, `s3://unidata-nexrad-level2`, are a
  secondary source for historical playback, testing, and chunk-stream fallback. The
  legacy `noaa-nexrad-level2` bucket stopped receiving updates September 1, 2025 and is
  not used.
- **Access:** Public, no authentication required, no API key
- **Latency:** Individual chunks (~100° of azimuthal coverage each) are available within
  seconds of the antenna completing that portion of the scan — the lowest sweep is
  typically displayable 30–60 seconds into a volume, well before the volume completes.
- **Update cadence:** A full volume completes every 4–6 minutes in clear air mode, every
  1–2 minutes in precipitation mode; individual chunks arrive continuously throughout.
- **Protocol:** HTTPS (S3 REST API — `ListObjectsV2` for chunk discovery, plain HTTP GET
  for chunk bodies; no AWS SDK required)
- **Format:** NEXRAD Level II real-time chunk format — `-S` (start), `-I`
  (intermediate), `-E` (end), each BZ2-compressed after a short envelope header. See
  [nexrad-binary-format.md](nexrad-binary-format.md) and ADR-0011/ADR-0012.

### Map Imagery Tiles

Deferred to post-v1.0 ([ADR-0027](../adr/0027-tile-image-decoding.md)).

### Surface Observations — METAR (ADR-0035)
- **Source:** NOAA/NWS Aviation Weather Center, `https://aviationweather.gov/api/data/metar`
  — one fixed host (`http_ingest::AWC_HOST`), contacted only when `obs.enabled = true`
- **Access:** Public HTTPS, no credentials; `format=raw`; batches of 40 station ids
- **Update cadence:** `hours=2` at launch, then `hours=1` every 5 minutes
- **Format:** raw METAR/SPECI text, one report per line, decoded by `obs::metar`
- **Positions:** the station table — built-in `obs/stations.txt` merged with the operator's
  `$XDG_DATA_HOME/radar-workstation/stations.txt`, read once, never fetched

### Placefiles — deferred post-v1.0 (ADR-0034)
- **Source:** User-configured URLs (NWS, third-party providers); not in v1.0

---

## Threads

The data pipeline is a small, fixed set of named std threads, with no async runtime
([ADR-0036](../adr/0036-std-threads-no-async-runtime.md)). Every concurrency primitive
(threads, the `Watch`, shutdown, `block_on`) is defined in `rt`
(`crates/radar-workstation/src/rt/`), and `pipeline/` composes them.

```
main  (winit event loop + wgpu + egui, or headless::run)
 │   reads AppState::snapshot() once per frame; blocks on nothing
 │
 ├─ rw-stdin      headless only: waits for stdin EOF
 ├─ rw-live       supervise { S3Poller::run(sink = Chain(Live)) }            always
 │                  poll · fetch · decompress · decode · assemble · grid · apply
 ├─ rw-backfill   anchor wait, then supervise { backfill::fetch }            launch only, if history.backfill
 │   └─ rw-bf-chain   (scoped) run_chain → Chain(Backfill), fed by sync_channel(32)
 └─ rw-obs        supervise { obs::task::run }                               if obs.enabled, windowed only

 http-dns         detached, at most one per client, only while a DNS lookup is in flight
```

`rw-live` hands the cold start's folder listing and anchor to `rw-backfill` once, through
an `AnchorSlot` (a `Watch`, first publish wins). Every thread writes to `AppState` with
short write locks; only `main` reads it.

Four properties hold by construction:

- **One live unit is one thread.** The poller calls the chain directly as its
  `ChunkSink` (`pipeline/chain.rs`), so it cannot poll again until the last chunk has been
  decoded, gridded and applied. Backpressure is structural, not configured.
- **Supervision restarts the whole unit from `Idle`.** `supervise` runs in place on the
  unit's thread, with `catch_unwind` and a backoff of 1 s doubling to 30 s, reset after 5
  clean minutes. It rebuilds the `S3Poller`, `VolumeAssembler` and `S3Client` together,
  which gives ADR-0012's "costs at most one volume" recovery. Backfill's chain thread is
  scoped to its attempt, so it is joined, and its panic re-raised, before a restart.
- **Every blocking wait is bounded on shutdown.** Sleeps end at once, sockets are aborted
  through `AbortHandle`, DNS and connect take at most 5 s, and waits on a watch or a
  channel take at most 50 ms. The table is in `rt/mod.rs` and ADR-0036 §5.
- **The render loop owns the main thread.** `rt::block_on` is used only for wgpu's async
  adapter and device requests at start-up.

### The live path, one chunk

```
rw-live: S3Poller                                          chunks bucket
  every poll_interval (deadline-based, start to start):
    ListObjectsV2 SITE/<seq>/ start-after=<last key>  ───►
    for each new key, in order:
      GET key  ───►  chunk bytes
      sink.chunk(envelope)            (same thread: Chain)
        decompress (BZ2)
        nexrad-decoder: parse_radial_stream / parse_metadata_stream
        VolumeAssembler: on_chunk / on_start_chunk  →  SweepClosed / VolumeClosed
        compute::handle_event  →  StateUpdate[]  (grid, or Echo Tops/VIL at close)
        AppState::apply_event_from(update, Live)  (one short write lock)
      last key := key
    sink.idle(now)  →  assembly watchdog tick
main: AppState::snapshot()  →  owned StateSnapshot, each redraw
```

### Shutdown

The window closes, or stdin reaches EOF in headless mode. `main` calls
`Pipeline::shutdown()`, which sets the shutdown watch, aborts every `AbortHandle` (a
blocked socket read returns at once) and joins every thread. Errors seen during shutdown
are not reported as faults. The config save then writes only the keys that changed. A
dropped `ShutdownTrigger` also counts as shutdown, and `Pipeline`'s `Drop` triggers and
aborts without joining, so an early return cannot leave a thread polling.

### NEXRAD Polling (`rw-live`)

The chunk bucket keys objects as `SITE/<volume-sequence>/<timestamp>-<n>-<kind>`, where
`<volume-sequence>` is an unpadded per-site **cyclic counter over 1–999** — it rolls
`999 → 1` (observed 2026-09-03) and is *not* monotonically increasing, and it also does
not sort lexically in numeric order (`"78"` sorts after `"709"`). The poller tracks
position as a `VolumeSeq` (`crates/radar-workstation/src/ingest/volume_seq.rs`), which
carries no `Ord`; ordering across a possibly-wrapped listing comes from `VolumeWindow`.
See `crates/radar-workstation/src/ingest/s3_poll.rs` (`S3Poller::poll_once`) for the
authoritative implementation.

```
1. On startup, resolve the selected radar site identifier (e.g. KTLX) and list the site
   prefix with delimiter=/ (list_volume_folders) to enumerate volume-sequence directories
   as CommonPrefixes, parsed numerically
2. Anchor cold start to the newest retained volume (cold_start_target, wrap-aware via
   VolumeWindow), so the first poll fetches the current volume. The poller never walks
   backwards; the volumes behind the anchor are the launch backfill task's (below)
3. Each poll, list the single volume-sequence directory `target` via ListObjectsV2, using
   start-after within that directory only — fixed-width <timestamp>-<n>-<kind> filenames
   make lexical order chronological there
4. Classify each new key by its -S / -I / -E suffix and fetch chunk bodies one after
   another (ADR-0014: the client holds one keepalive connection, no connection pool).
   Each chunk is handed on as soon as its GET returns, and the key cursor moves past it
   once it is fed, so a failure resumes at the failed key (ADR-0033 §9.2)
5. Decompress each chunk (strip the volume header for -S; BZ2-decompress the block(s))
6. Hand the decompressed message stream to the NEXRAD decoder (see below)
7. Feed the decoded radials to the volume assembly state machine (ADR-0012), which
   accumulates them into the in-progress VolumeScan and grids each sweep as it closes
8. On seeing an -E chunk, advance `target` to the next volume-sequence directory
   (successor function, rolls 999 → 1) for the following poll
9. Wait until the previous poll's start plus the polling interval (default 5 seconds);
   a late poll runs once and re-bases, never bursts (ADR-0036 §9)
10. Repeat from step 3
```

**Skipped-sequence recovery (S1-W3a):** if a volume-sequence directory never
appears — an RDA restart that skips sequence numbers, observed live (79→90, 92→165,
195→268) — the poller no longer stalls waiting on a directory that will never exist. It
tracks empty polls since the last key seen for the current target; past a threshold
(~60s) with no key ever seen, it re-lists the bucket's volume folders and re-anchors
forward *in time* if a genuine gap exists — "forward in time" rather than "forward
numerically" because across the 999 → 1 wrap the live volume is numerically smaller, so
the comparison is `VolumeWindow::is_after` (position in the retained arc), not `>`. A
volume that produced real data but then stalls mid-
volume (past a longer, ~5 minute threshold) is abandoned and the poller advances to the
next one, leaving the assembly layer's own watchdog to mark that volume `TimedOut`. See
`S3Poller::apply_recovery` / `next_target` in `s3_poll.rs`.

**Observable poller health (S1-W3b):** the poller publishes `IngestStatus` through an
`rt::Publisher` (`Polling` / `Retrying{attempts}` / `Stalled` / `ReAnchoring`), the last
success time, and a typed `IngestErrorKind`. `AppState::snapshot()` reads it through the
matching `rt::Reader`, and the status bar shows it (FR-DA-5).

### Launch Backfill (ADR-0033)

See `crates/radar-workstation/src/ingest/backfill.rs` and `pipeline::run_backfill`.

```
1. Wait for the live poller's first successful poll; it hands over its cold-start
   folder listing and anchor once, through an AnchorSlot (the bucket is listed once)
2. backfill_targets: walk back from the anchor with VolumeSeq::pred (wrap-aware), up to
   history.frames − 1 listed volumes, newest first, skipping absent sequence numbers
3. For each target: list the volume directory on backfill's OWN S3Client (a second
   connection to the same bucket), then fetch its chunks one by one, retrying a failed
   request up to 3 times
4. Admit the volume once the previous one has closed in the ring (waiting at most 30 s)
   and the ring has room (FrameRing::has_room_behind); stop if there is none. Chunks
   fetched before admission are held and sent in order on admission (ADR-0033 §9.4)
5. Send each chunk of an admitted volume, in key order, to rw-bf-chain, which runs
   backfill's own assembly -> compute -> apply chain (pipeline::run_chain,
   Origin::Backfill); the ring inserts the frame behind the live head
   (FrameRing::behind_mut), never displacing it
6. Stop on N volumes, an exhausted listing, a full ring, a failed volume, or shutdown,
   and report it once as Event::BackfillFinished
```

The second connection exists only while backfill runs, and `history.backfill = false`
removes it. Progress is published as `IngestStatus::backfill` and shown as
"Backfill k/N".

### Volume Assembly (ADR-0012)

`crates/radar-workstation/src/assembly/`. The chunk stream
offers no atomic "volume complete" guarantee, so an explicit state machine tracks
assembly: `Idle → AwaitingData → Accumulating`. Each sweep closes independently as its
end-of-elevation signal arrives (or is inferred from the next elevation number), and the
volume itself closes on `-E` receipt, on the next `-S` arriving early (`Superseded`), or
on a watchdog timeout (`TimedOut`). `VolumeScan` carries this completion status
explicitly so downstream layers can indicate incomplete data without withholding it — a
visible gap is preferable to silently modifying data already rendered. `VolumeAssembler`
is a pure, synchronous core (no I/O, no clock access — `now` is a parameter). The
pipeline chain drives it chunk by chunk and calls its watchdog tick between chunks and
on idle polls (`pipeline/chain.rs`).
Message 5 (VCP definition) is decoded and wired into the assembler's `VolumeContext`,
falling back to the RVOL block on whichever radial carries one when a `-S` chunk was
missed or unreadable. See ADR-0012 for the full state machine, per-chunk-type
missing-data handling, and the rationale against a late-data waiting window; see
`docs/archive/plans/stage-0-1-close-the-acquisition-path.md` for the measured 1.5s wall-clock
time from poller start to first `SweepClosed` (against FR-DA-3's 30-60s target).

### Surface Observation Task (`obs::task`, ADR-0035)

Runs on `rw-obs`, spawned by `Pipeline::spawn_obs` only on the windowed path and only
when `obs.enabled = true`; supervised as its own unit (`TaskKind::Obs`).

```
1. Load the station table (built-in ⊕ operator file), place every
   station within 460 km of the site (world position, local north). None in range → stop,
   never fetch.
2. AppState::apply_obs(Stations)
3. For each batch of 40 ids, one after another on one AwcClient connection, 1 s apart:
   GET /api/data/metar?ids=…&format=raw&hours=N. A response of ≥ 400 lines may be
   truncated (AWC's cap is silent): halve the batch and fetch each half once.
4. obs::metar::decode every line, on the same thread
5. AppState::apply_obs(Reports | Unchanged | Failed) — one short write lock on the obs
   lock, never the radar lock
6. Sleep 5 minutes (ended at once by shutdown) and repeat with hours=1
```

---

## NEXRAD Decoder

The decoder is an internal library, cleanly separated from the rest of the application,
with its own test suite. It accepts a decompressed message stream and returns a
structured volume scan representation or a typed error.

### Input
A decompressed NEXRAD message stream, Message 31 format only (ADR-0011 — the chunk
stream carries no other format). Chunk classification and BZ2 decompression happen in
the ingest layer before the decoder sees any bytes; the decoder itself performs no
decompression.

### Output
A `VolumeScan` struct containing:
- Site identifier and metadata (lat/lon, elevation, scan time)
- A collection of `Sweep` structs, one per elevation angle
- Each `Sweep` contains its radials, and each radial its moment blocks: reflectivity,
  velocity, spectrum width, and the dual-pol moments ZDR, CC (RHO), PHI and CFP where
  present.
  KDP is not decoded (it is a derived product, deferred with Q8)
- Gates stay as their raw stored integers, with each block's `scale` and `offset`.
  Physical units are computed on demand, `physical = (raw − offset) / scale`, which is
  what lets the compute layer grid the raw values directly (ADR-0020)

### Error Handling
The decoder returns typed errors for all failure modes: truncated files, corrupt
headers, unsupported format versions, and decompression failures. The application
handles these gracefully: a failed decode is logged, the chunk is skipped, and what is
already displayed stays. The UI does not crash.

### Testing
The decoder has a dedicated test suite spanning two sites (KDOX, KTLH), three scan
modes (VCP 35 clear-air, VCP 212 precipitation with SAILS/MRLE, VCP 121 legacy),
two eras (current and a 2010 pre-dual-pol archive file), both resolution variants, and
a committed hostile-input corpus (structural truncation, hostile pointers/counts/framing)
run through a seeded-mutator fuzz test on plain `cargo test` — mirroring the pattern
`http-ingest` established. See `crates/nexrad-decoder/TESTING.md` for the current
coverage table and the gaps that remain (only two sites; no VCP 12 fixture; no
mid-volume dropped-moment fixture).

Remaining target coverage (FR-ND-8):
- More sites, to sample regional hardware/firmware variation
- Additional VCPs beyond the three currently covered

---

## Compute Layer

`crates/radar-workstation/src/compute/`. The stage between assembly and the applier,
called inline by the pipeline chain: `poller → assembly → compute → apply → AppState`,
all on one thread (`pipeline/chain.rs`). As each sweep closes
(`AssemblyEvent::SweepClosed`), `compute::handle_event` grids every in-scope product
present on it (`compute::grid::grid_all_base_products`). Running inline keeps exactly one
grid job running per chain, which keeps the "no rayon yet" decision honest (ADR-0005
erratum). Gridded results are returned as `compute::StateUpdate`, and the chain retains
them (as cheap `Arc` clones) for the accumulating volume's reflectivity, needed to derive
Echo Tops/VIL when the volume closes `Complete`.

### Products Derived

v1.0 scope, resolved 2026-08-05 (Q8, ADR-0020's §3.1 sketch; REQUIREMENTS.md
FR-RP-1/2/3):
- **Base reflectivity, base velocity, spectrum width** — all sweeps
- **ZDR (differential reflectivity), CC (correlation coefficient)** — all sweeps
  carrying them; decoded regardless per FR-ND-4, gridded identically to the base three
  once gridding is generic across moments
- **Echo Tops, VIL** — derived from the accumulating volume's retained reflectivity
  grids at volume close (`compute::derived`)

Deferred post-v1.0 (Q8/Q9; REQUIREMENTS.md FR-RP-4/5):
- **Storm-relative velocity** — needs a storm motion vector input mechanism that
  doesn't exist before Stage 4's UI
- **KDP, PHI, CFP** — KDP needs a real differentiation-over-range algorithm; PHI/CFP
  are diagnostic quantities of low value to a general operator
- **Velocity dealiasing** — deferred with fold indicators instead: range folding gets
  its own palette entry, and the Nyquist velocity is carried on every velocity grid for
  a future legend/status-bar readout

### Output

**Amended from the original RGBA sketch (ADR-0020, S3-a).** Each `(sweep, product)`
becomes a `compute::grid::SweepGrid` — a single-channel 8-bit polar grid where the cell
*is* the raw NEXRAD value (`0`=no-data, `1`=range-fold, `2..=255`=`(raw−offset)/scale`)
— plus a `compute::palette::ColorLut`, a 256-entry RGBA table compiled once per product
from a GRLevelX-format `.pal` file (`compute::palette`, ADR-0021; bundled defaults or a
user override from `paths::data_dir()`). RGBA for the full seven-moment set exceeds the
128 MB per-instance GPU budget (~200 MB); R8+LUT fits comfortably (~50 MB) — see
ADR-0020's memory table. The render loop (Stage 4) uploads both and does one 1D LUT
lookup per pixel in the fragment shader — it still performs no per-gate colour mapping
or product computation at render time, which is the property this section's original
RGBA wording was protecting.

### Retention

Once a sweep is gridded, its raw radials are released — `RadarState` holds grids, not
`Sweep`s (ADR-0018's errata). The last `Arc<Sweep>` anywhere in the process is dropped
right after gridding, in `compute::handle_event`.

---

## Shared Application State

`crates/radar-workstation/src/state/`. Resolved as
Q4; full rationale in [ADR-0018](../adr/0018-shared-application-state.md). Not the
single outer `Arc<RwLock<AppState>>` this document previously described: `Arc<AppState>`
holds an interior `RwLock<RadarState>` scoped to radar data only, plus the
`rt::Reader<IngestStatus>` the poller publishes to and a bounded
event log behind its own `Mutex`. View state — pan, zoom, active product/sweep, window
geometry — is owned outright by the render loop and never enters `AppState` at all;
nothing in the data pipeline can reach it even by mistake. `AppState::snapshot()` is the
only read API: it takes the read lock, clones `Arc`s and `Copy` fields, and drops the
lock before returning, so holding a lock guard across a frame is impossible by
construction rather than a rule to remember.

### Contents (of `RadarState`, the one locked structure)
- The active site (`&'static Site`, from the bundled table — S2-W3)
- A bounded ring of retained volumes, oldest → newest (`state::history::FrameRing`,
  Stage 6a Part B, [ADR-0030](../adr/0030-volume-history-retention.md)). Each `Frame`
  holds **only its own volume's** closed sweeps (`BTreeMap<u8, DisplaySweep>`,
  `DisplaySweep.grids: Vec<Arc<SweepGrid>>` — S3-g) and, once the volume completes, its
  own Echo Tops/VIL (`BTreeMap<DisplayProduct, Arc<SweepGrid>>`) and `VolumeSummary`
  (FR-DA-5). Bounded by an operator-set frame count and byte budget
  (`RetentionPolicy`), oldest evicted first, newest never evicted.
- A `revision: u64` counter, incremented on every applied change, that the render loop
  uses (Stage 4) to skip GPU texture re-upload when unchanged (FR-DR-5)

The merged live view Stage 2 through 5 displayed — the newest sweep per elevation
number, carried across volume boundaries so a closing volume never blanks the display
(ADR-0012, FR-DA-3) — is **derived**, not stored: `AppState::snapshot()` folds the ring
newest-first (`state::history::live_sweeps`/`live_derived`), stopping at the first frame
whose VCP differs from the newest frame's. `StateSnapshot` keeps `sweeps`/`derived`/
`last_complete` with their original meanings for every existing consumer, and adds
`frames: Vec<Arc<history::Frame>>` — the whole retained ring, at the cost of one
refcount bump per frame — for Stage 6a Part C's timeline, the first consumer that reads
it directly.

Surface observations are additive, as ADR-0018 expected: a second lock,
`AppState::obs: RwLock<Arc<ObsState>>`, beside `radar`, written by the obs task through
`apply_obs` and read as one `Arc` clone in `StateSnapshot::obs` (ADR-0035 §6). The tile
cache is deferred out of v1.0 (ADR-0027). User settings and application status in the sense of "what the
render loop currently has selected" are view state (above), not part of `RadarState`.

### Access Pattern
- **Writer:** the data pipeline, through `AppState::apply_event` (`compute::StateUpdate`,
  Stage 3) and `AppState::report` (typed events, to both the stderr sink and the bounded
  in-memory log)
- **Reader:** the render loop (Stage 4), once per frame, through `AppState::snapshot()`
- Write locks are held only long enough to apply one event. The render loop never
  blocks waiting for a long-running write, and a poisoned lock (a panic while holding
  it) is recovered rather than propagated, so a task restart (S2-W2's supervision)
  cannot leave every subsequent `snapshot()` panicking too.
- Writers are the pipeline threads (`rw-live`, `rw-bf-chain`, `rw-obs`); the only reader
  is the main thread.

---

## Data Flow on Site Change

**Not built (Stage 7).** The site is fixed for the life of the process today (FR-SS-2,
FR-SS-3 open). The seam a runtime site change would use already exists:
`AppState::reset(site)` clears the history ring and bumps the revision, under one write
lock. The intended sequence is:

```
1. User selects a new site
2. Shut down the live and backfill units (Pipeline::shutdown semantics)
3. AppState::reset(new site)
4. Spawn new units for the new site; reproject the overlay bundle off the render loop
5. The render loop sees the empty ring and shows its loading indicator
6. The first sweep for the new site arrives and renders
```

The target is the new site's most recent sweep within 5 seconds (NFR-P).

---

## What the Data Pipeline Does Not Do

- Does not render anything.
- Does not modify user settings.
- Does not communicate with other running instances.
- Does not make any network connection not explicitly initiated by polling logic
  (the live poller and, while it runs, launch backfill's second connection to the same
  bucket, ADR-0033) or, when `obs.enabled = true`, the one surface-observation host
  (ADR-0035).
- Does not write to any location outside the application's designated cache directory.
