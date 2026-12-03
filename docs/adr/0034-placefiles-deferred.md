# ADR-0034: Placefiles Deferred to Post-v1.0

## Status
Accepted (2026-11-27)

Decision D-1 of [`design/surface-obs.md`](../../design/surface-obs.md). Reverses the
Stage 5 close-out stance that "placefiles are **not** deferred from v1.0". Defers
FR-DA-7 and FR-PF-1…6, and closes Q6 and Q21–Q24 as "deferred with the feature". The
parked design is [`design/placefiles.md`](../../design/placefiles.md). This ADR follows the
treatment [ADR-0027](0027-tile-image-decoding.md) gave map tiles.

## Context

GR2Analyst gets station plots, warnings, storm reports and lightning from placefiles.
These are third-party text files fetched from user-configured hosts and drawn with PNG
icon sheets their authors name. `design/placefiles.md` contained that risk carefully:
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
   reason `placefiles.md` needed an image codec at all (Q23). That is the cost ADR-0027
   deferred tiles to avoid.

The most-used placefile content for this application's operator is surface observations.
That content has a first-party source with a closed set of inputs, recorded in
[ADR-0035](0035-surface-observations.md).

## Decision

1. **FR-DA-7 and FR-PF-1…6 are `[DEFERRED — post-v1.0, ADR-0034]`.** Their text is kept,
   the way FR-DA-6 was handled.
2. **Q6, Q21, Q22, Q23 and Q24 are closed as deferred with placefiles.** None of them was
   answered. Each is answerable again from `design/placefiles.md` and its corpus method if
   the feature returns.
3. **`design/placefiles.md` is the parked design of record.** It is not deleted and not
   edited beyond its status line.
4. **What is given up** is the general way to bring in other data: warnings and local storm
   reports, spotter networks, lightning (commercial, and in practice placefile-only), and
   custom layers. Warnings can follow ADR-0035's pattern later from a fixed NWS source. The
   NWS CAP feed is XML, and `quick-xml` (ADR-0016) is already in the tree. That is a
   separate decision and is not made here.

### The way back

Deferred, not out of scope. The lower-risk way back is **local-file sources only**
(`placefiles.md` D-4 already defines them). That brings back user-supplied overlays with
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
