# Nitro — design spec

## Purpose

Nitro makes AI coding agents' test loops beastly fast. An agent invokes its test command dozens of times per session — not occasionally, like a human — so the cost that actually dominates isn't just "which tests run," it's the cold-start tax (interpreter startup, imports, `uv`'s environment resolution) paid fresh on every single invocation. Nitro eliminates that tax with a warm daemon, combines it with real from-scratch test-impact analysis (only run tests a change could affect), and wires both directly into how an agent actually calls tests — transparently, through a Claude Code hook, with zero workflow change required.

## Goals

- A warm daemon (`nitrod`) that keeps a project's test environment alive between invocations instead of cold-starting every time.
- From-scratch, correctness-first test-impact analysis (not a testmon wrapper — testmon is used only as a development-time correctness oracle, never a runtime dependency).
- A Claude Code hook that transparently routes the agent's own habitual `pytest`/`uv run pytest` Bash calls through Nitro, plus a plain `nitro` CLI for direct/human/other-agent use.
- Terse, agent-native output by default — token cost matters here the same way wall-clock does.
- A public, reproducible benchmark harness proving the speed claim against the strongest existing competitor, not just against doing nothing.
- Architecture designed for multiple languages from day one (a clean adapter interface), with exactly one adapter (Python/pytest) built, hardened, and correctness-proven in v1.

## Non-goals (v1)

- JS/TS (or any other language) support. The adapter interface must not preclude it, but no second adapter ships until Python's correctness is proven on a real corpus — this is a deliberate, reasoned sequencing decision (see "Sequencing" below), not scope-cutting.
- No cloud/hosted component of any kind. Nitro is a local daemon; nothing about its value proposition depends on infrastructure this project operates.
- No IDE integrations (VS Code extension, etc.) in v1 — CLI + Claude Code hook only.
- No general build-system replacement (this is not a Bazel/Nx competitor for arbitrary build orchestration) — scope is strictly test execution.

## Sequencing

Building two from-scratch impact-analysis engines (Python + a second language) simultaneously, on top of a brand-new daemon architecture, concentrates too much unproven risk in one v1. The single highest-risk question in this whole project is "does the impact-analysis engine ever silently skip a test that should have run" — a dangerous, hard-to-detect failure mode if wrong, and the thing that determines whether the tool is trustworthy at all. v1 proves the daemon/protocol/hook contracts on one real, well-precedented language (Python — matching the actual complaint that motivated this project, and Python's coverage-based dependency tracking has decades of prior art to validate correctness against). A second language becomes the immediate next plan once Python is proven, inheriting an already-correct platform rather than co-discovering bugs in it alongside a second, less-precedented impact-analysis problem (JS has less mature prior art here than Python does).

## Architecture

### The daemon (`nitrod`, Rust)

One warm worker process per project, kept alive between invocations. For Python: a process with the venv already activated and the target modules already imported, so a subsequent test run pays zero interpreter-startup or import cost. The daemon owns:
- The source→test dependency graph for the project (built from coverage data reported by the instrumentation shim, see below).
- Deciding, given a diff, which tests are impacted.
- Dispatching selected tests to the warm worker and collecting results.
- A small local API over a Unix domain socket — never a real network listener, no host/port, no remote reachability of any kind by construction.

### The instrumentation shim (Python, thin)

Test-impact analysis fundamentally requires observing which source lines each test touches, and that observation can only happen from inside the language runtime itself — a Rust process outside Python cannot see this without cooperation. A minimal pytest plugin (the only Python-side component in the entire project) uses Python's own trace hooks during a run to record per-test line coverage, and reports that back to the daemon over the same local socket. All the actual graph-building, diffing, and selection logic lives in the Rust daemon — the shim's only job is emitting raw trace events.

### CLI (`nitro`, Rust)

- `nitro run` — ensures a warm daemon exists for the current project (starting one transparently if not; the first call pays cold-start once, every call after is warm), computes the impacted test set from the current git diff, runs only those against the warm worker.
- Default output is terse and agent-native: test counts and pass/fail by default, full tracebacks only for actual failures. Verbose output is opt-in (`--verbose`), not the default — the default assumes a token-conscious agent consumer, not a human who wants to opt into brevity.
- `nitro bench` — runs the benchmark harness (see below) and prints a report.

### Claude Code hook

A `PreToolUse` hook matching Bash commands that look like test invocations (`pytest`, `uv run pytest`, etc.) and transparently rewrites them to route through `nitro run` instead. The agent's own habitual command gets accelerated with no behavior change required from it — this is the "zero friction" property the whole positioning depends on.

## Correctness validation (the gating milestone)

Since a wrongly-skipped test is a dangerous, silent failure mode, v1's actual release gate is not "it's fast," it's "it never produces a false negative." Method: run Nitro's impact analysis against real Python codebases with real git history (a corpus assembled for this purpose, not synthetic fixtures alone), and differentially compare its selected test set, commit by commit, against (a) pytest-testmon's own selection (used purely as a development-time oracle — never a runtime dependency) and (b) "run everything," as ground truth. Ship only once this differential shows zero false negatives across the full corpus. A false positive (running a test that wasn't strictly necessary) is a performance cost, tolerable; a false negative (skipping one that should have run) is a correctness failure and is not.

## Error handling

Whenever impact analysis cannot establish confident coverage for a file (a new file, a dynamic import pattern it doesn't yet understand, a gap in the trace data), the resolution is always toward running that file's tests unconditionally, never toward skipping them. Silence or uncertainty in the dependency graph must never be interpreted as "safe to skip."

## Benchmark harness

A corpus of real Python repos with real test suites at varying scale (small/medium/large), driven through a session simulator that mimics real agent behavior: many repeated test invocations per session with incremental diffs between each, not a single isolated run — this is the pattern where the warm daemon and impact analysis compound, and a naive single-run benchmark would understate the real effect. Three comparison arms measured: plain pytest (full suite, no optimization), pytest-testmon (the strongest existing competitor — already does impact analysis, no warm daemon), and Nitro.

On top of the simulated harness: a live run using real Claude Code working an actual coding task against a real repo, with Bash calls routed through the Nitro hook versus not, measuring real end-to-end session wall-clock time — the literal scenario the project exists for, not a proxy for it.

The harness ships as part of the repo (`bench/`, the `nitro bench` command) and is fully reproducible by anyone — it serves double duty as the internal release gate and as the credibility evidence for any speed claim made publicly (same role the Lantern Maker GIF plays for sketchling, and the CI network-check plays for openglass: show the receipts, don't just assert them).

**Headline target**: 10x faster than pytest-testmon specifically (not just vs. plain pytest), measured as total session wall-clock across the simulated multi-invocation harness. This is the harder, more meaningful bar — it isolates the warm-daemon's real contribution rather than re-proving that impact analysis alone helps (which testmon already demonstrates). The vs.-plain-pytest number will likely be substantially higher than 10x and is worth reporting too, but 10x-vs-testmon is the number the project is actually accountable to.

## Testing

- Rust unit tests for the daemon's dependency-graph and test-selection logic against constructed graphs (not requiring a real Python process).
- Integration tests running real pytest suites end-to-end against a real warm daemon.
- The differential-oracle correctness validation above is the actual release gate, run against the real corpus — not a substitute for the above, an addition to it.
- Benchmark harness runs are not pass/fail unit tests but are tracked and reported (`nitro bench`) as part of every release.

## Open questions / future work

- Exact scope of the Python adapter's "dynamic import pattern" fallback list needs real-world tuning against the correctness corpus — expect iteration here, the same way spriteling's rig math and openglass's loop-detection heuristics both needed real-data passes before shipping.
- Distribution: likely a compiled Rust binary wrapped for npm install (matching the `esbuild`/`swc`/`uv`/`ruff` pattern used elsewhere in this exact tooling lineage) alongside direct crates.io/cargo installation — not yet decided which ships first.
- JS/TS adapter: the explicit, immediate next project once Python's correctness gate passes, not a someday — architecture (the daemon's adapter interface) must not need rework to add it.
