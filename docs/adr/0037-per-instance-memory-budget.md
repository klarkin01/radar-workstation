# ADR-0037: Per-Instance Memory Budget

## Status
Accepted (2026-12-13)

Amends [ADR-0030](0030-volume-history-retention.md) §5 (the default `history.budget_mb`)
and the memory row of `REQUIREMENTS.md` §4.1 (NFR-P). The retention mechanism of ADR-0030
is unchanged.

## Context

ADR-0030 bounds the history ring by two limits, `history.frames` and
`history.budget_mb`, and evicts the oldest frame until both hold. It chose the defaults
`12` and `320` (MiB), and expected the precipitation VCPs to "buy the full 12". They did
not. The budget counts grid bytes, and the ring admits while its bytes are under the
budget, so the frame count at the defaults is `floor(320 MiB / frame size)`:

| VCP | Use | Frame size | Frames at 320 MiB | Volume time | Loop at the defaults |
|---|---|---|---|---|---|
| 12 | severe, fast update | 28.2 MB (26.9 MiB) | 11 | 4.2 min | ~46 min |
| 212 | severe, range-folding mitigation | 30.8 MB (29.4 MiB) | 10 | 4.5 min | ~45 min |
| 215 | general precipitation | ~36–40 MiB (from 8–9 frames observed) | 8–9 | 6.0 min | ~48–54 min |
| 35 | clear air | 39.8 MB (38.0 MiB) | 8 | 7.0 min | ~56 min |

Frame sizes are ADR-0030's measurements, and the VCP 215 figure is inferred from the
frames launch backfill retained (ADR-0033 §9.6). Volume times are the nominal ones in
`vcp.rs`, so a volume takes minutes, not the "~20 s" ADR-0030 §5 said (corrected there).

So the configuration said 12 frames and the operator got 8–11, on every VCP measured. The
events `HistoryBudgetBound` and `BackfillFinished { reason: HistoryFull }` reported it,
but a default should not create the condition it then warns about. Launch backfill
(ADR-0033) takes its count from retention, so it stopped short for the same reason.

The ~520 MB that this produced per instance was a target (200 MB + the budget), not a
hard limit enforced anywhere. The only limit enforced at run time is the ring's budget.
The process's own memory above the ring measured about 150 MB, so the real per-instance
cost is about the budget plus 150 MB, plus driver mappings in a windowed run.

## Decision

### 1. The byte budget stays as the mechanism

Volume size depends on the incoming data, not on the operator. A frame count alone is "as
much memory as the next N volumes happen to need". The byte budget turns that into a
number the operator sets, which is the Stability as Ethics reason, and it stands whatever
the default is. Multiple instances are a core use case (NFR-P-1) and must not communicate
(BC-4), so there is no shared budget: each instance has its own bound.

Sizing the default from the machine's memory (`MemTotal`) was rejected. It would make the
footprint depend on the machine, which is harder to approve and to reason about, and it
still could not know how many other instances are running.

### 2. Defaults: 12 frames, 512 MiB

`history.frames = 12`, `history.budget_mb = 512`. The frame count is then what binds on
every measured VCP: 512 / 12 = 42.7 MiB per frame against ~38 MiB measured at the
largest, about 25 % headroom. A volume larger than that (VCP 12 or 212 with several
MESO-SAILS cuts, for example) gets fewer frames and is reported through the existing
events. `timeline.loop_frames` already defaults to 12, so the loop the timeline plays and
the history it plays from now match. The loop at the defaults is about 50–84 minutes,
depending on VCP.

### 3. Ceilings unchanged

`history.frames` stays at most 64 and `history.budget_mb` at most 4096. 64 frames is about
4.5–7.5 hours of data. Going past 64 would also mean revisiting the GPU budget for older
frames (`HISTORY_GPU_BUDGET_BYTES`, 76 MiB, about 60 older frames of one product).

### 4. Accepted footprint

A default instance's memory target becomes **< 712 MB** (200 MB + 512 MiB), and four
default instances come to about 2.8 GB. The sizing assumption is four instances on an
8 GB machine that is also running a browser. Smaller machines are served by configuration
(`history.budget_mb = 96`, or `0` for the Stage 5 footprint), not by the default.

Options not taken:

- **Keep 12 / 320.** 8–11 frames held, < 520 MB per instance. The frame count is not
  what it says.
- **16 / 640.** A loop of about 67–112 minutes at < 840 MB per instance, about 3.4 GB at
  four. Reasonable if a default loop longer than an hour matters more than the
  four-instance footprint.
- **Drop the budget, frames only (12 / 4096).** Gives up the reason the budget exists
  (§1).

### Follow-up

Trailing-gate trimming (storing each grid only out to its last non-zero gate) is the next
memory measurement, before any work on compacting frames behind the head. It is not a
decision.

## Consequences

- `state::history::DEFAULT_HISTORY_BUDGET_BYTES` is 512 MiB.
- `REQUIREMENTS.md` §4.1's memory row keeps its form (< 200 MB + `history.budget_mb`),
  which now evaluates to < 712 MB at the default. `QUICK-START.md` states the new default.
- An operator who set `history.budget_mb` explicitly sees no change. One who relied on the
  default sees more memory used (up to about 190 MiB more) and a full 12-frame loop.
- Launch backfill fetches up to 11 volumes instead of stopping at 7–10, which adds about
  5 s per extra volume to the time it takes, on the second connection.
