# ADR-0035: Surface Observations From METAR

## Status
Accepted (2026-11-27)

Decided 2026-11-27. The AWC measurements behind §5 were taken 2026-11-28 and are given
there. Resolves Q26. Adds FR-SO-1…6 and amends BC-1,
FR-CP-1, FR-DR-3 (layer 7), the scope of [ADR-0014](0014-http-ingest-own-the-boundary.md), and
departs from the [ADR-0006](0006-bundle-shapefiles.md) erratum's "zero startup parse
failure mode" for one table. It follows [ADR-0034](0034-placefiles-deferred.md), which
deferred placefiles.

## Context

ADR-0034 deferred placefiles. Their most-used content for this application's operator is
the station plot: sky cover, wind, temperature, dewpoint, weather and pressure at each
airport around the radar. That content does not need a third-party file. METAR reports are
measured by automated ASOS/AWOS sensors, distributed by the NWS Aviation Weather Center
(AWC), and written in a WMO/ICAO-standard text format. AWC serves them from one HTTPS
host.

## Decision

### 1. One fixed destination, one client with no host argument

- `http_ingest::AWC_HOST = "aviationweather.gov"`, a `&'static str` in `host.rs` beside
  `Bucket`. It is the bare host, not `www.`, because AWC asks API clients to connect "via
  HTTPS and not using www subdomain".
- `http_ingest::AwcClient::new()` takes no host. Its only request is
  `GET /api/data/metar?ids=…&format=raw&hours=N`, built by `request::metar_query`, which
  rejects anything that is not 1–400 ids of 3–6 `[A-Z0-9]` characters, or hours outside
  1–24, before a byte is sent. The commas are sent as `%2C`, which AWC accepts.
- `S3Client` and `AwcClient` both wrap one private `session::Session`. That is the
  connect-and-retry-once logic moved out of `S3Client` unchanged; every existing
  `http-ingest` test passes untouched. Redirects are never followed (ADR-0026 §4).
- `ClientConfig::obs()`: 2 MB body cap and a 15 s body timeout. A 400-report response
  measured at 32 kB, so the cap is about 60× headroom.

**ADR-0014 scope amendment.** ADR-0014 scoped `http-ingest` to S3. It now covers exactly
three destinations: `Bucket::Chunks`, `Bucket::Archive` and `AWC_HOST`. No public item
takes a hostname, and none is built from configuration or network data. The crate's doc
comment states the set.

### 2. Opt-in, and the display toggle is separate

- `obs.enabled`, **default `false`**, is read-only in the ADR-0019 sense. It alone decides
  whether the obs task, and with it the `AwcClient`, exists. With it `false` no
  connection to `aviationweather.gov` is ever opened. Headless never spawns the task:
  it draws nothing, so a connection there would be unused.
- `view.obs` (the `O` key) toggles display only, and is persisted like `view.highways`.
  Pressing `O` with `obs.enabled = false` shows a one-line hint and fetches nothing.
  Letting the key start a fetch was rejected: it needs a control channel from the render
  loop into the pipeline, reversing the one-way data flow, and it moves the BC-1 decision
  from the auditable config file into a keypress.
- **Keys and chrome.** `O` is the one new key (`render/input.rs`, the F1 table and
  `QUICK-START.md`). The status bar shows nothing while the obs layer is healthy
  (Instrument Principle). When it is failing or stale (no success for three polls) it
  shows one accent item naming the error and the newest report's age. The F1 overlay
  gains one obs block: the source host, the age of the last success, the station counts
  (table, in range, reporting), the undecoded-token summary, and the operator file's path
  with its accepted, rejected and removed counts.

**BC-1.** The complete network destination set is: the configured NEXRAD source (the two
`Bucket` hosts), and `aviationweather.gov` only when `obs.enabled = true`. An auditor
confirms the second from one config line. **What the destination learns:** the station
ids in the request show which area the operator is watching. The S3 key (`SITE/…`)
already shows the same to the bucket. The request carries the generic
`User-Agent: radar-workstation/<version>` and nothing else that identifies the operator.

### 3. Raw METAR text, an owned decoder

`format=raw`, one report per line, decoded by `obs::metar::decode`. AWC's XML/JSON
(decoded fields plus lat/lon, readable with `quick-xml`) was rejected. It ties both
decoding and positions to one vendor schema, and AWC's own schemas change: the
`/api/data/dataserver` compatibility layer is marked deprecated. Raw METAR is the one
format every other source shares, so the source stays replaceable. The decoder reads
only the groups a station plot needs. It is token-tolerant: an unrecognised token is
counted and skipped, a trend group (`BECMG`/`TEMPO`/`NOSIG`) never overwrites the
observation, and only a line without a station id and a `DDHHMMZ` time is undecodable.
`DDHHMMZ` resolves to the latest matching instant no later than now + 10 min. Over the
20,854 reports Phase 0 fetched, it decoded every line, at about 0.6 µs per line in a
release build.

### 4. The station table: one format, one parser, built-in plus operator file

- The built-in table is `crates/radar-workstation/src/obs/stations.txt`, 7,738 METAR
  stations worldwide, generated by `utility/obs-stations/generate.py` from AWC's
  `stations.cache.json.gz`. That cache is the same station set the METAR endpoint answers
  for. `rank` is AWC's `priority` (0–9), or 9 when AWC gives none. The data is NOAA/NWS
  and public domain (weather.gov/disclaimer).
- It is compiled in with `include_str!` and goes through the same `obs::stations::parse`
  as the operator's `paths::data_dir()/stations.txt`, as palettes do. The operator's file
  adds, replaces (by id), removes (`!ID`), or replaces the whole table
  (`replace-builtin`). That makes it the complete answer to "which stations do I see?",
  because only stations in the merged table, within 460 km, are requested.
- Both palettes and stations read their optional user file through one helper,
  `paths::read_optional_text`.

**Departure from the ADR-0006 erratum.** The NEXRAD site list is a generated `const` table
so that it has "zero startup parse failure mode". The station table is parsed at startup
instead. A generated table would give the built-in and operator tables two
representations and two code paths. The property is kept by a test:
`obs::stations::tests::the_built_in_table_parses_cleanly` asserts zero rejected lines and
at least 7,000 stations, and a second test asserts the table is sorted with no duplicate
ids.

### 5. The query, calibrated against AWC's silent cap

AWC returns at most 400 entries per request. **Truncation is silent**: a 150-id `hours=6`
request came back as a plain 200 with exactly 400 lines and no marker. So:

- **Batch size 40 ids.** The busiest hour across 30 days of archive at the highest-ranked
  stations near KLOT, KFWS, KTLX, KDOX and KOKX averaged at most 5.5 reports per station
  (KDOX). 40 ids × 5.5 is 220 reports against the 400 cap. The single worst station-hour
  was 15 (KDOV). Sizing for that would have needed 12 requests per poll at KLOT, and the
  halving retry covers it instead.
- **Halving retry.** A response with ≥ 400 lines is treated as truncated. Its batch is
  halved and each half fetched once more. A half still at the cap raises
  `ObsResponseAtCap`.
- **Cadence.** At launch, `hours=2`, which covers the default 12-volume loop plus the
  90-minute lookback for hourly stations; `hours=3` would have needed 13 requests at KLOT.
  After that, `hours=1` every 5 minutes. Requests go one after another on one keep-alive
  connection, 1 s apart, so several instances launched together stay inside AWC's 100
  requests per minute. The densest measured site, KLOT with 312 stations in range, takes
  8 requests per poll.

**Measured 2026-11-28 ~01:30Z** by `tests/fixtures/metar/scan.py`, against the built-in
table, one `hours=1` request per 50 ids:

| Site | Stations ≤ 460 km | Reporting (1 h) | Requests per poll at 40 ids | Bytes per poll |
|---|---|---|---|---|
| KMSX (sparse) | 133 | 96 | 4 | 11.8 kB |
| KCBW (sparse) | 133 | 105 | 4 | 15.4 kB |
| KOKX (dense) | 195 | 176 | 5 | 27.8 kB |
| KLOT (dense) | 312 | 294 | 8 | 47.8 kB |
| KDOX (dense) | 232 | 214 | 6 | 33.1 kB |
| KTLX (plains) | 215 | 197 | 6 | 26.5 kB |
| KFWS (plains) | 226 | 203 | 6 | 29.1 kB |

- Every response was a 200 with a `Content-Length` body: no `Content-Encoding`, no
  `Transfer-Encoding`, and no redirects. A station with no data is a 204 with an empty
  body. Plain and `%2C` commas are both accepted.
- One report per line, always prefixed `METAR ` or `SPECI `. Reports come grouped by
  station, newest first, so truncation drops whole later stations and the tail of the
  last one.
- **Reports per station.** 30 days of archive (2026-10-29 to 11-27) for the four
  highest-ranked stations within 150 km of KLOT, KFWS, KTLX, KDOX and KOKX, 20 stations in
  all: the busiest-hour batch mean was 5.5 reports per station (busiest 3 h: 14.25), and
  the single worst station-hour 15 (worst 3 h: 33). Whether those 30 days held a true
  severe-weather outbreak at these sites was not verified. Four AWOS stations (KIKK,
  KSEP, K1F0, KCQB) hit the 400 cap on each 10-day request, so their figures are lower
  bounds.

### 6. Store, retention, time matching

`AppState` gains a second lock, `obs: RwLock<Arc<ObsState>>`, beside `radar`, so radar
writes and obs writes never contend. Writes are copy-on-write, a snapshot costs one `Arc`
clone, and a poisoned lock is recovered. Reports are kept per station, deduplicated by
`(obs_unix, kind)`. A `COR` replaces the report it corrects. Reports older than
`history.frames × 10 min + 90 min` are evicted, with at most 64 per station. A
station shows its newest report at or before the displayed time and no older than 90
minutes. The displayed time is the wall clock when live and the volume's start time
otherwise, through `render::timeline::time_context`, its first caller. A failed poll
keeps the last good reports. Three failures in a row show one accent status item.

### 7. The station plot

- Drawn with egui shapes at `Order::Background`, in the painter city labels use, before
  the labels. It is compositing layer 7. There are no wgpu pipelines and no textures. The
  sky circle is a convex fan and pennants are filled triangles.
- Wind barbs are rotated by **local north at the station**. In a site-centred azimuthal
  equidistant frame, north rotates away from screen-up with distance (about 0.05 rad, or 2.9°,
  at 400 km east of KDOX). `north_rad` is computed once at load, by projecting a point 1 km
  north of each station.
- **Barb side:** Northern Hemisphere convention. Barbs go on the clockwise side of the
  staff, seen from the station looking out along it, which is toward low pressure by
  Buys Ballot's law. A west wind's barbs point north. This is pinned by
  `render::obs::tests::a_west_wind_staff_points_west_and_its_barb_points_north`.
- **Colour:** light yellow `(255, 236, 140)` over a near-black shadow. It was chosen by
  ADR-0032's method: CIE76 ΔE of the glyph colour against every `SolidColor`/`Color` entry
  of the seven bundled palettes and the background.

  | Candidate | Background ΔE | Minimum ΔE (entry) |
  |---|---|---|
  | near-white (235, 238, 245) | 90.8 | 3.9 (spectrum width 8) |
  | white | 96.7 | 0.0 (spectrum width 10) |
  | cyan (120, 230, 255) | 88.8 | 15.0 (ZDR −2) |
  | **light yellow (255, 236, 140)** | **102.8** | **26.1 (ZDR 1)** |
  | rose (255, 150, 220) | 88.3 | 40.1, but rose is the highways colour |

- The declutter pass (`render::labels::select`) is generalised to sized boxes with a key,
  and runs once over site labels, then station plots (table rank, then distance), then city
  labels. Observations are data, and in this instrument data beats place names. With the
  layer hidden, the pass is exactly the Stage 5 one.
- The cursor readout appends the nearest plotted station within 12 px: its id, name and
  report age, and the raw METAR wrapped to four lines. That is where remarks and the `$`
  maintenance flag reach the operator.

### 8. Bounds

Response body 2 MB. 400 reports per response (halve and retry once). METAR line 512 bytes.
64 tokens per report. Station file 4 MB, 50,000 stations, 512-byte lines, with the
partial result kept and one event raised. 2,000 stations in range, with the furthest
dropped. 64 reports per station.

## Consequences

- One more destination, of the same kind as `Bucket`, behind a default-off config key.
- The obs task is its own supervised unit (`TaskKind::Obs`) on the existing runtime. It
  costs one `spawn_blocking` decode every 5 minutes, which measured 0.6 µs per report.
- The render loop gains a declutter input and egui shapes. It still never fetches,
  decodes or projects (BC-7). Pan and zoom upload nothing.
- The built-in table goes stale as stations change. The operator file is the field fix,
  and the generator is the release fix. F1 shows the table, in-range and reporting counts.
- The archive's `date=` parameter reaches 30 days back. That is noted for archive playback
  (Stage 6a D2–D4), which this ADR does not cover.

## Erratum (added by ADR-0036, 2026-12-05)

The Consequences line "on the existing runtime. It costs one `spawn_blocking` decode every
5 minutes" now reads: the obs task is its own supervised unit on its own thread,
**`rw-obs`**, and decodes inline on that thread every 5 minutes. There is no async runtime
([ADR-0036](0036-std-threads-no-async-runtime.md)). The cost is unchanged (0.6 µs per
report).
