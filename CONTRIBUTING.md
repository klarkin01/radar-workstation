# Contributing

## Build and test

See the root [`README.md`](README.md#build-and-test) for the build, test, lint, and
audit commands.

## Before adding a dependency

**No new dependency without an ADR.** This is the project's most distinctive
constraint. Every direct dependency in `crates/` is deliberate and recorded in
`docs/adr/` — see the index in [`docs/README.md`](docs/README.md#architectural-decision-records-adr).
If your change needs a new dependency, propose the ADR first; adding the dependency
without one means the work gets redone.

This applies to `crates/`. `utility/` is looser — see below — but still worth a note in
the PR description.

## The `utility/` boundary

Nothing in `utility/` is imported by any crate in `crates/`. It exists for development
tasks: cross-validating the decoder, exploring file structure, generating test
fixtures. Logic that belongs in the product gets reimplemented in Rust in `crates/`,
not promoted out of `utility/`. See [`utility/README.md`](utility/README.md) for what's
there and what it's for.

## DRY

Per `PHILOSOPHY.md`'s Principle 4 (Clean, Uncomplex Code): code adheres to the DRY
principle. Before adding a new abstraction or duplicating logic, check whether an
existing module already owns that responsibility.

## Before proposing an architectural change

Read the relevant ADR in `docs/adr/`, then [`docs/PHILOSOPHY.md`](docs/PHILOSOPHY.md) —
it predates and supersedes every architectural decision in this repository, and design
choices are evaluated against it first.

## Documentation

Four rules keep the documentation true after a merge. CI enforces the first one in part.

1. **Working documents stay local.** Plans, spikes, audits and reviews are written outside
   the repository, in a local, git-ignored directory. No tracked file names that
   directory, a working document's filename, or an ID defined only in a working
   document. Before a branch merges, what it decided goes into an ADR (a new ADR, or a
   dated erratum on an existing one), and what it measured goes into the ADR or
   architecture document that owns the claim. Anything else becomes plain prose, or is
   dropped. **Findings are not decisions:** an audit or review finding gets no public
   trace of its own. When one is fixed, the fix and any decision it forces land the usual
   way, in code and ADRs.
2. **One fact, one home.** Each fact below is kept in one place. Everywhere else links to
   it and does not restate it, not even as a summary.
3. **Code cites stable IDs.** A comment cites `ADR-NNNN §n`, a requirement ID (`FR-`,
   `NFR-`, `BC-`), or an open question (`Qn`). An ADR's own numbered decisions count only with
   the ADR number written beside them (`ADR-NNNN D-n`). Any other plan-local ID names its
   document (`stage-4-first-pixels.md S4-c`) or is replaced.
4. **A merge sweeps status.** A change that completes a work item updates
   [`README.md#status`](README.md#status), and greps the tree for the work item's name and
   for "next work item".

| Fact | Its one home |
|---|---|
| Project status: what is built, what is next | [`README.md#status`](README.md#status) |
| Repository layout | [`README.md`](README.md#repository-layout) |
| Build, test and lint commands | [`README.md`](README.md#build-and-test) |
| Documentation index and ADR titles | [`docs/README.md`](docs/README.md) |
| Technology stack | [`docs/architecture/overview.md`](docs/architecture/overview.md#technology-stack) |
| Threads, shutdown and supervision | [`docs/architecture/data-flow.md`](docs/architecture/data-flow.md#threads) |
| Compositing layer order | [`docs/architecture/rendering.md`](docs/architecture/rendering.md#layer-rendering-order) |
| Performance targets | [`docs/REQUIREMENTS.md`](docs/REQUIREMENTS.md) §4.1 |
| Keys, CLI and configuration keys | [`QUICK-START.md`](QUICK-START.md) |
| Network destinations | [`SECURITY.md`](SECURITY.md) |
| NEXRAD byte layout | [`docs/architecture/nexrad-binary-format.md`](docs/architecture/nexrad-binary-format.md) |
| Chunk bucket layout and retention | [ADR-0011](docs/adr/0011-chunk-stream-data-source.md) |
| Open questions | [`docs/open-questions.md`](docs/open-questions.md) |

`docs/archive/` holds point-in-time records (executed plans, early inventories). It is
closed: nothing new is added to it, and its bodies are not edited.

## Formatting

There is no `rustfmt.toml`, and adopting one is a deliberately deferred decision. Some
existing code intentionally departs from default `rustfmt` output. Do not run
`cargo fmt` across the tree — it will produce a large, unrelated diff.

## CI

The workflow in `.github/workflows/` has not yet run on a real GitHub Actions runner.
If your PR is the first to trigger it, failures may reflect the workflow itself rather
than your change — flag it rather than assuming your code is at fault.
