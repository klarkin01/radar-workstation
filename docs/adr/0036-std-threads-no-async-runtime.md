# ADR-0036: Std Threads; No Async Runtime

## Status
Accepted (2026-12-05)

Supersedes [ADR-0004](0004-use-tokio.md). Amends, by dated errata,
[ADR-0005](0005-use-rayon.md), [ADR-0014](0014-http-ingest-own-the-boundary.md),
[ADR-0018](0018-shared-application-state.md), [ADR-0025](0025-bundled-overlay-geometry.md),
[ADR-0027](0027-tile-image-decoding.md) and [ADR-0035](0035-surface-observations.md).
Decided 2026-12-02; implemented and measured 2026-12-04.

## Context

ADR-0004 chose tokio for concurrent tile, placefile and radar fetching. That premise went
away when tiles were deferred (ADR-0027) and then placefiles (ADR-0034). What was left is
at most three connections per instance: the live poller, launch backfill (ADR-0033) and
surface observations (ADR-0035). Each sends its requests one at a time (ADR-0014), and
gridding was already serialized. The one async feature the code relied on was
cancellation by `select!`, so that shutdown was prompt.

The cost of keeping tokio was exposure, not function:

- **Size and `unsafe`.** tokio with `mio` and `socket2` is about 130,000 lines of source
  with about 1,470 `unsafe` sites, more than the rest of the network boundary together
  (the C in `ring` excepted).
- **Defects in the APIs used.** RUSTSEC-2026-0384 (October 2026) was a use-after-free in
  `tokio::time::Interval` on the multi-threaded runtime, which is exactly how the live
  poller used it. The lockfile never shipped the affected release, by luck of timing.
- **Coupling in the TLS path.** A rustls release could not be adopted until
  `tokio-rustls` published a matching one.

The CI break that prompted the review (`pin-project-lite` releases yanked upstream) was
not caused by tokio, and removing it would not have prevented it: the same crate stays in
the tree through `winit → tracing`.

Options considered:

| | Option | Verdict |
|---|---|---|
| A | Keep tokio, harden (current-thread runtime, pin the LTS line) | not taken |
| B | Partial: blocking `http-ingest` with the app on tokio, or the reverse | rejected: either half still needs a runtime, or a shim written to be thrown away |
| C | Remove: std threads, blocking `std::net`, synchronous rustls | **chosen 2026-12-02** |
| D | Hand-rolled executor and epoll reactor | rejected: `unsafe` FFI, a timer wheel and waker bookkeeping, which is where RUSTSEC-2026-0384 lived |
| E | Another runtime (`smol`, `async-io`) | out of scope: a swap, not a removal |

Before the change, the concurrency code was assessed for how cleanly it could move. It
was already mostly confined to the pipeline, the ingest drivers and `http-ingest`, and the
removal was done in two steps: first gather every primitive behind one module boundary
while still on tokio, then replace what was behind it.

## Decision

### 1. No async runtime

The pipeline runs on `std::thread`, blocking `std::net::TcpStream`, and the synchronous
rustls API (`rustls::ClientConnection` with `StreamOwned`), which the `rustls` crate
already ships. No dependency was added. `tokio`, `tokio-macros`, `tokio-rustls`, `mio`
and `socket2` left the lockfile.

### 2. The runtime boundary is the `rt` module

Concurrency primitives (threads, channels, watches, shutdown, blocking on futures) are
defined in `rt` (`crates/radar-workstation/src/rt/`). Domain modules use them through
`rt` and do not reach for a runtime or `std::thread` directly. `http-ingest` owns its own
socket I/O and its DNS helper.

`rt` is a module of `radar-workstation`, not a crate. It has one consumer, and
`http-ingest` needs only its own `AbortHandle` (§5). `rt` depends on `std` only, never on
`http-ingest` or on domain types, so it can be extracted later unchanged.

### 3. Threads

```
main  (winit render loop, or headless::run)
 ├─ rw-stdin      headless only: waits for stdin EOF
 ├─ rw-live       supervise { S3Poller::run(sink = Chain(Live)) }   always
 ├─ rw-backfill   anchor wait, then supervise { scope {             launch only, if history.backfill
 │                    fetch → sync_channel(32) → rw-bf-chain: Chain(Backfill) } }
 └─ rw-obs        supervise { obs::task::run }                       if obs.enabled, windowed only
     (http-dns    at most one per client, only while a DNS lookup is in flight)
```

- **The live unit is one thread.** The poller hands each chunk straight to the chain
  (decode, assemble, grid, apply) through a `ChunkSink`. Backpressure is therefore
  structural: the poller cannot poll again until the chain has caught up, which is the
  property ADR-0018 §3.5 asked the bounded channels to provide. One thread also means a
  chain panic can never hide behind a healthy-looking poller that is sitting in empty
  polls.
- **Backfill keeps its fetch/grid overlap.** Its fetcher runs on `rw-backfill` and its
  chain on a scoped `rw-bf-chain`, joined by one bounded channel, so the next volume
  downloads while the previous one grids (ADR-0033 §6).
- **Threads are named and have an explicit stack.** Names are at most 15 bytes (Linux
  truncates longer ones). The stack is 2 MiB (`rt::THREAD_STACK_BYTES`), Rust's default
  and the size gridding always ran with. A smaller stack saves no RSS, because untouched
  stack pages are never resident, and a stack overflow aborts instead of unwinding.

### 4. Supervision runs in place

`supervise` runs inside the unit's own thread:
`loop { catch_unwind(attempt) → Ok: return; Err: report, back off, retry }`. There is no
supervisor thread. Backoff starts at 1 s and doubles to a 30 s cap, and resets after five
minutes of clean running. A panic restarts the whole unit from scratch, with a fresh
poller and `VolumeAssembler`, so ADR-0012's "restarting from Idle costs at most one volume
of continuity" holds.

A unit that needs a second thread (backfill only) spawns it inside the attempt with
`std::thread::scope`. A scope joins every thread it spawned before it returns, even while
unwinding, and re-raises a child's panic, so no thread outlives its attempt.
`AssertUnwindSafe` is justified at the call site: `AppState` recovers poisoned locks
(ADR-0018), every attempt rebuilds its own state, and the `rt` publishers shared across
attempts recover poison the same way.

### 5. Shutdown

Shutdown is "set the flag, abort the handles, join", written once in
`Pipeline::shutdown`. Every blocking wait in a pipeline thread observes it within a stated
bound:

| Wait | How shutdown ends it | Bound |
|---|---|---|
| Sleep between polls, retry delay, obs gap, supervisor backoff | `Shutdown::sleep`, a wait on the shutdown watch itself | immediate |
| Blocked socket read or write, TLS handshake | the client's `AbortHandle` shuts the socket down | immediate |
| DNS and TCP connect | not interruptible; ends at the connect deadline | ≤ 5 s (`Timeouts::connect`) |
| Waiting on another watch (backfill settle, anchor) or a channel | `Shutdown::wait_on` / `Shutdown::recv`, in 50 ms slices (`rt::SHUTDOWN_SLICE`), checking the flag between slices | ≤ 50 ms |
| Gridding one sweep | runs to completion; the flag is checked before the next chunk | one sweep |

- **A closed signal counts as shutdown.** If the `ShutdownTrigger` is dropped without
  being triggered, every `Shutdown` reports `is_set()`.
- **Composition owns the abort handles.** `http-ingest` knows nothing of `Shutdown`. It
  exposes one std-only type, `AbortHandle`, which a caller passes to a client with
  `S3Client::new(bucket).with_abort(handle)` or `AwcClient::new().with_abort(handle)`.
  `S3Client::new(bucket: Bucket)` keeps its signature (ADR-0026), and no hostname enters
  the API, so the closed destination set is untouched. `Pipeline` makes one handle per
  network unit, for the unit's whole life, and gives a clone to every client a restart
  builds, so there is no registry and nothing to deregister.
- **Errors seen during shutdown are not reported.** When a request fails while shutdown is
  set, the driver returns without publishing `Retrying`, without a failure event and
  without retrying. An abort is not a fault.

### 6. One `Watch` primitive

`rt::watch(initial) -> (Publisher<T>, Reader<T>)`, a `Mutex` plus a `Condvar`, serves
every one-value, many-readers use: the shutdown signal, ingest status
(`Reader<IngestStatus>`, read by `AppState::snapshot`), backfill's closed-volume counter,
and the cold-start anchor hand-off (first publish wins). Every wait takes a timeout. The
predicate is checked under the mutex the notifier takes, so a lost wakeup cannot happen,
and the worst case of any timing fault is a bounded delay, never a hang. Locks recover
poison as `AppState` does.

### 7. DNS on a bounded helper thread

`getaddrinfo` cannot be cancelled. The dialler runs each lookup on a detached `http-dns`
thread and waits for it only until the connect deadline. A lookup that outlives the
deadline is kept, and the next dial waits on the same lookup instead of starting another.
A hung resolver therefore costs at most one parked thread per client, never a growing
number. DNS and the TCP connect across every resolved address share one connect deadline.

### 8. HTTP phases are deadlines

Each `http-ingest` phase (connect, TLS, headers, body) has one deadline computed when the
phase starts. Before every read or write, the socket timeout is set to the time left in
the phase. A peer that sends one byte at a time can no longer hold a phase open past its
limit, which the earlier per-read timeouts allowed. **The request write is inside the
headers phase:** a write that times out is `Timeout { phase: Headers }` and is not
retried, since part of the request may have been sent.

### 9. Poll cadence is deadline-based

The next poll is scheduled at the previous poll's start plus the interval. If that time
has already passed, the poller polls once at once and re-bases on the current time,
without catching up. A recovering link gets one request, not a burst of missed ticks. Each
poll fetches everything new, so no data differs. This was the one intended timing change.

### 10. Verification without a model checker

The poller and backfill drivers are tested offline through a `ChunkStore` trait and an
in-memory fake bucket that can fail, hang and page like S3. Hanging requests end through
the abort handle, as in production. `loom` was not added: it is a new dependency, and the
design above (one `Condvar` primitive, every wait timed, predicates under the notifier's
mutex) makes it unnecessary for safety.

### 11. tokio is banned

`deny.toml` lists `tokio` and `tokio-rustls` under `[bans] deny`. A future dependency that
pulls an async runtime back in fails CI, and the owner decides.

## Consequences

- One less runtime, and about 133,000 lines and 1,470 `unsafe` sites less in the network
  path. The production dependencies of `http-ingest` are `rustls`, `webpki-roots` and
  `bytes`.
- rustls fixes no longer wait on a third crate's release.
- A future feature that wants many concurrent fetches gets one thread per source, which is
  fine for a handful. If one ever needs dozens, a small fixed worker pool over
  `sync_channel` is still std only.
- The one shutdown bound that cannot be shortened is a connect in progress (≤ 5 s). It is
  stated, not hidden.
- Gridding runs on the unit's own thread. Shutdown during backfill waits for the sweep
  being gridded (§5), which measured at up to ~0.5 s.

## Measured

2026-12-04, AMD Ryzen 5 9600X, 30 GiB, Linux 7.3.6, release build, live KDOX, against a
baseline taken the same day on the tokio build.

| Check | Before (tokio) | After |
|---|---|---|
| `Cargo.lock` packages | 309 | 304 (only the five crates above removed; no version changed) |
| CI commands (build, test, clippy, `cargo deny`, `cargo audit`) | clean | clean |
| Steady-state poll, 0 / 1 new chunks (median of 3) | 23.9 ms / 72.4 ms | 25.2 ms / 68.5 ms |
| Cold-start poll at a matched 28 chunks | 1.281 s | 1.291 s |
| Backfill done (median of 3) | 32.74 s | 31.02 s |
| Backfill peak RSS (median of 3) | 481 MiB | 413 MiB |
| Shutdown, idle / during backfill (median of 3) | 7 ms / 7 ms | 4 ms / 59 ms |
| Threads, steady state | 4–5 (main, stdin, 2 workers, blocking pool) | 3 (main, `rw-stdin`, `rw-live`) |
| VmHWM, steady state, default config | 454 MiB | 453 MiB |
| VmRSS, `history.backfill = false`, 180 s | 77 MiB | 40 MiB |

Four simultaneous headless instances (KDOX, KLWX, KOKX, KDIX) for 300 s each ingested
normally, each with 3 threads and VmHWM 430–449 MiB, using about 1.9 % of one core per
instance with launch backfill included.

**First sweep.** The < 2 s first-sweep gate was not met as first measured (median
3.00 s). The cause was not this change: both fetch loops downloaded a whole batch before
handing any of it on. The diagnosis, the fix and the re-measurement are in
[ADR-0033 §9](0033-launch-backfill.md#9-erratum-latency-to-first-render-2026-12-04).

Not run: the windowed measurements (obs on and off) and the hybrid-GPU recipes of
ADR-0024, which need an operator at a display.
