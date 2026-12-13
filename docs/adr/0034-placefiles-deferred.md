# ADR-0034: Placefiles Deferred to Post-v1.0

## Status
Accepted (2026-11-27)

Decided 2026-11-27, when Stage 6 was revised to surface observations. Reverses the
Stage 5 close-out stance that "placefiles are **not** deferred from v1.0". Defers
FR-DA-7 and FR-PF-1…6, and closes Q6 and Q21–Q24 as "deferred with the feature". The
parked design is summarised in the [appendix](#appendix-the-parked-design-in-brief). This
ADR follows the treatment [ADR-0027](0027-tile-image-decoding.md) gave map tiles.

## Context

GR2Analyst gets station plots, warnings, storm reports and lightning from placefiles.
These are third-party text files fetched from user-configured hosts and drawn with PNG
icon sheets their authors name. The placefile design contained that risk carefully:
HTTPS only, icons fetched only from the placefile's own host, and the PNG decoder behind
an approval step. Three exposures still came with the feature itself, and no amount of
containment removed them:

1. **Destinations nobody can list in advance.** BC-1 allows user-configured URLs by the
   letter, but they are the hardest thing to defend in a government or defense approval.
   Today the complete destination list is two `&'static str` hostnames in
   `http_ingest::Bucket`.
2. **Geometry written by third parties, drawn over live radar as if it were
   authoritative.** HTTPS proves which server sent a placefile. It does not prove that
   the warning polygon in it is correct.
3. **An image decoder on input from the network.** Observation placefiles were the main
   reason the placefile design needed an image codec at all (Q23). That is the cost ADR-0027
   deferred tiles to avoid.

The most-used placefile content for this application's operator is surface observations.
That content has a first-party source with a closed set of inputs, recorded in
[ADR-0035](0035-surface-observations.md).

## Decision

1. **FR-DA-7 and FR-PF-1…6 are `[DEFERRED — post-v1.0, ADR-0034]`.** Their text is kept,
   the way FR-DA-6 was handled.
2. **Q6, Q21, Q22, Q23 and Q24 are closed as deferred with placefiles.** None of them was
   answered. Each is answerable again from the appendix and its corpus method if the
   feature returns.
3. **The appendix below is the parked design of record** (rewritten 2026-12-13, see
   Erratum).
4. **What is given up** is the general way to bring in other data: warnings and local storm
   reports, spotter networks, lightning (commercial, and in practice placefile-only), and
   custom layers. Warnings can follow ADR-0035's pattern later from a fixed NWS source. The
   NWS CAP feed is XML, and `quick-xml` (ADR-0016) is already in the tree. That is a
   separate decision and is not made here.

### The way back

Deferred, not out of scope. The lower-risk way back is **local-file sources only**
(the appendix's D-4 line already defines them). That brings back user-supplied overlays with
no network fetch, and draws icons as markers unless the image question (Q23) is reopened.
That route removes exposures 1 and 3 completely and leaves exposure 2 with the operator who
chose the file.

## Consequences

- BC-1's destination list loses its placefile clause. Surface observations add one fixed
  host instead (ADR-0035).
- Compositing layer 7 is surface observations, not placefiles (`rendering.md`).
- No placefile parser, no arbitrary-host HTTP client, and no image codec exist in v1.0.
  `http-ingest` keeps a closed, compile-time destination set.
- An operator who depends on a placefile-only feed (lightning, most notably) has no
  substitute in v1.0. This is stated here rather than discovered.

## Erratum (2026-12-13)

Decision 3 originally named a working design document as "the parked design of record",
to be kept and not edited beyond its status line. That document was never published, so a
reader of this ADR could not reach it. Decision 3 now names the appendix below, which
keeps the substance of every decision the parked design made, and enough of its method
to reopen Q6 and Q21–Q24 without it.

## Appendix: the parked design in brief

None of these was built or accepted. They are what the placefile design had settled on
when it was parked, kept so that reopening the feature starts from them rather than from
nothing.

- **D-1 (Q6), directive subset.** Measured on a corpus first, then frozen. Expected v1.0
  subset: `Title:`, `Refresh:`/`RefreshSeconds:`, `Threshold:` (file-level and inside
  `Object:`), `Color:`, `Font:` (pixel size only), `Line:`, `Polygon:` (ear-clipped,
  filled), `Triangles:`, `Text:`, `Place:`, `Object:` (anchor plus screen-pixel offsets),
  `IconFile:`/`Icon:`, `TimeRange:`. Anything else (`Image:` included) is skipped, counted
  per directive and reported once per fetch, never fatal.
- **D-2 (Q24), configuration.** Numbered keys `placefile.N.url`,
  `placefile.N.refresh_seconds` and `placefile.N.enabled`, N in 1–8. Order is the number.
  `enabled` is written back like `view.highways`; the others are read-only. No runtime
  add, remove or reorder UI.
- **D-3 (Q21), HTTP policy.** One in-crate policy type in `http-ingest`, not ADR-0026's
  three-crate split: a hand-rolled ASCII-only `HttpsUrl`, a `UrlClient` per placefile on
  the shared `Session` connect-and-retry rule, a `Host:` header with `:port` when not 443.
  Redirects never followed. 16 MB body cap.
- **D-4 (Q22), sources.** HTTPS only; `http://` rejected at config load with a named
  error. **A local absolute path is a first-class source**, read at the same interval
  under the same cap, opening no connection. TLS trust is `webpki-roots` only; a private
  CA is served by the local-file source.
- **D-5, poll interval.** First present of the config override, the file's
  `RefreshSeconds:`, `Refresh:` × 60, then 60 s; clamped to 30–3600 s with the clamp
  reported. First fetches staggered by index × 2 s.
- **D-6, geometry.** One new wgpu `TriangleList` pipeline for thick lines and fills, the
  width in screen pixels so zoom re-uploads nothing; fills share the pipeline. Owned
  O(n²) ear-clipping, polygons capped at 4,096 vertices; a polygon that will not
  triangulate draws as its outline.
- **D-7, text, markers and `Threshold:`.** Through egui at `Order::Background`, painted
  below city and site labels, with no declutter of their own. An item is hidden when the
  view's half-height in nautical miles exceeds its threshold; `999` means always.
  Visibility memoised on the view key, revisions and time context.
- **D-8, time.** Items without `TimeRange:` always draw (they are the latest fetch). Items
  with one draw only when the displayed time is inside it. While the timeline is not
  live, a notice says "placefiles: latest fetch, not loop time". No placefile history.
- **D-9 (Q23), icons.** First a neutral marker at each `Icon:` position, with no new
  dependency. Then, behind owner sign-off, `png` contained exactly as ADR-0027 §2
  specifies for tiles (PNG only, header dimension gate ≤ 2048², decode inside
  `catch_unwind`). Owning a PNG decoder was rejected.
- **D-10, icon fetch.** Same scheme, host and port as the placefile only; for a local file,
  a relative path inside its directory with no `..`. Anything else draws the marker and
  F1 names the reason. Sheets cached in memory, never on disk.
- **D-11, state.** A second lock in `AppState` (`RwLock<PlacefileState>`) beside `radar`,
  holding render-ready data built off-thread. Enabled or disabled is view state and never
  enters `AppState`. Surface observations later took this pattern (ADR-0035 §6).
- **D-12, keys.** `P` toggles all of layer 7, `F2`–`F9` toggle placefiles 1–8. The status
  bar is silent while healthy and shows one accent item for a failing placefile. F1 gains
  a placefile table.
- **D-13, headless.** No placefile fetch in headless; it draws nothing.
- **D-14, bounds.** Body or file 16 MB; 500,000 lines; 4,096 vertices per item; 16 MB of
  placefile vertex bytes across all placefiles (highest-numbered dropped first); items
  beyond 2,000 km of the site dropped; 256 bytes per string, 2 kB hover; 8 icon sheets per
  placefile, each ≤ 2048², ≤ 16 MB decoded across all.

**Corpus method.** The operator supplies the placefile URLs they actually use (no guessed
third-party URLs). A dev-only, standard-library script records, per URL, scheme, status,
redirects, size, a directive histogram, refresh and threshold values, the largest item,
and each `IconFile:` reference's origin and image format. Fixtures are committed only
where their terms allow, with synthetic reductions otherwise. The grammar and the
`Threshold:` reading are checked against the GRLevelX placefile manual.
