# nitro

Fast tests for AI coding agents. A warm Rust daemon keeps your test
environment alive between invocations (Python/pytest, JS/TS via vitest or
jest, and Go), combined with test-impact analysis: only run what a change
could actually affect, and when in doubt, run more.

```
nitro run
```

## Measured numbers

All numbers below are measured, not extrapolated, on real repos with real
git history and real test suites. Full methodology, per-repo results,
losses, and exclusions: [docs/benchmarks.md](docs/benchmarks.md).

**The agent edit loop** (edit a function, run tests, repeat -- the workload
nitro exists for), seconds per invocation:

| repo (tests) | nitro | pytest | pytest-testmon |
|---|---|---|---|
| click (1965) | **0.47** | 3.76 | 8.75 |
| jinja (909) | **0.31** | 1.50 | 1.50 |
| boltons (468) | **0.14** | 2.05 | 0.42 |
| no-op re-run (click) | **0.08** | 3.74 | 8.67 |

With speculation on (the daemon pre-runs the likely selection while the
agent is still thinking), a post-edit `nitro run` whose pre-run finished in
time is a sub-100ms cache lookup; measured speculation-arm means were
0.09s (boltons), 0.17s (jinja), 0.88s (click).

**Real-commit walks** (replaying actual git history commit by commit -- the
workload most hostile to selection): across 50 Python repos and 350
commits, nitro is **2.02x** plain pytest on total wall clock (45 repos won,
5 lost -- every loss but one a sub-5-second suite where fixed costs
dominate), and **2.61x** pytest-testmon (35 won). The losses are in the
report, named, with causes.

**TypeScript**: 9/9 repos won. **4.42x** cold `vitest run`, **3.69x**
`vitest run --changed`, and 0.27-0.29s per invocation in the edit loop
(vitest: 0.73-0.85s).

**jest**: measured on repos that really run jest (ms, swr, luxon).
**4.9x** cold `npx jest` on ms in the edit loop, where jest's own `-o`
impact mode gave almost no speedup. Two honest losses with named causes:
luxon's suite is red at HEAD and nitro re-runs known failures every
invocation, so it stays near full-suite time -- while `jest -o` ran 3.6x
faster there by returning exit 0 on a failing suite. swr keeps all source
at the workspace root, which today trips workspace mode's conservative
run-everything path (16.8s vs jest's 9.6s per edit; measuring this caught
and fixed a worse bug where nitro ran zero tests there). Requires
jest >= 24 (`@jest/core`).

**Go**: measured on chi and gin -- honest parity. `go test ./...` already
content-caches per package, so on real edits nitro is within a few percent
of it (the changed package's own test time dominates both). On no-op
re-runs nitro answers in 60ms where `go test ./...` takes 0.8-1.5s
(14-25x). The win here is agent-shaped output and package-level impact
preview, not raw edit-loop speed.

## Why not just pytest-testmon

Testmon does test-impact analysis well. What it doesn't address is the
process model: an agent invokes the test command dozens of times per
session, so cold-start cost (interpreter + imports + environment
resolution, paid fresh every invocation) dominates as much as which tests
run. Nitro keeps a warm worker with modules pre-imported, so an invocation
costs milliseconds of dispatch, not seconds of startup. In our measurements
testmon also failed outright (INTERNALERROR while still printing "N
passed") on 3 of 50 repos under Python 3.14, and on repos with `-m` in
their pytest addopts it silently stops deselecting.

## Correctness comes first

A selector that silently skips a test it should have run is worse than a
slow one. Nitro's rule everywhere: uncertainty resolves toward running
MORE, never less. New file, dynamic import, gap in trace data -- the
affected tests run unconditionally.

- `bench/correctness/run_validation.py` differentially validates nitro's
  selection against ground truth (run everything) across real commit
  history: **zero false negatives** is the release gate, and it passes.
- `nitro run --all` runs the full suite and scores it into a trust ledger:
  every clean full run that finds no failure selection would have missed
  increments a counter; a failure selection would NOT have caught prints a
  `SELECTION ALARM` naming the test. Selective testing with a falsifier,
  not faith.
- `nitro impact` shows exactly what would run and why before running it.

## Known incompatibility

A test that asserts on interpreter-global object accounting -- comparing
`len(gc.get_objects())` or a `sys.getrefcount` before and after -- can fail
under nitro while passing under plain pytest, because measuring per-test
coverage allocates. Found on sortedcontainers, whose `test_ref_counts`
asserts the object count returns to an exact baseline and sees two extra
objects. It is the honest limit of measuring anything: the measurement is
part of the process. `NITRO_TRACER=off` is not a workaround yet, and until
one exists these tests belong in a plain `pytest` run. This is the only
class of false failure known on the 50-repo corpus.

## Not just tests: `nitro check`

The same warm-verdict treatment for the project's own static checkers.
`nitro check` runs ruff and mypy (through dmypy, mypy's warm daemon) and
prints one combined verdict -- measured on a mid-size typed repo, 0.25s
where plain incremental mypy takes 1.5s after the same edit. Only checkers
the project has configured itself ever run, and when dmypy cannot honor a
project's mypy config it falls back to plain mypy and says so -- nitro never
silently changes which errors your own tooling would report.

On TypeScript projects `nitro check` runs the repo's own tsc with a managed
incremental build-info file: measured **2.3x** cold `tsc --noEmit` on a
large check (zod, 3.3s vs 7.5s) and parity on small ones -- identical to a
hand-primed `tsc --incremental`, with zero setup. A resident tsserver-style
warm checker (no re-parse per invocation) is the known next lever and is
not built yet.

## Install

Two binaries. That is the whole install -- the daemon embeds its own
workers (Python, vitest, jest, Go) and materializes them per project, so
there is no pip step and nothing to version-match. macOS and Linux
(x86_64/arm64); no Windows build yet.

```
curl -fsSL https://raw.githubusercontent.com/AnayGarodia/nitro/main/scripts/install.sh | sh
```

Or build from source:

```
cargo install --git https://github.com/AnayGarodia/nitro nitro-cli nitrod
```

Then, in any project (optional, one time):

```
nitro init   # Claude Code hook + CLAUDE.md section: agents use nitro automatically
nitro run    # first run establishes the baseline
```

## Using it from Claude Code

`nitro init` does three things: installs a PreToolUse hook that reroutes an
agent's habitual `pytest`/`vitest` invocations through `nitro run`
(translating the flags it was trying to use), appends a `## nitro` section
to CLAUDE.md so agents learn the commands up front, and gitignores
`.nitro/`. No agent behavior change required.

Useful commands, for humans and agents alike:

```
nitro run                    # tests impacted by your current diff
nitro run <paths> [-k EXPR]  # exactly your chosen subset, on the warm worker
nitro run --all              # full-suite confirmation run (feeds the trust ledger)
nitro run --base-ref <ref>   # impact vs a git ref instead of the last run
nitro impact                 # preview what would run, without running
nitro run --json             # structured output for agents
```

## CI

`docs/ci/nitro-ci.yml` is a copy-in GitHub Actions workflow: selective runs
on PRs (with automatic full-suite fallback whenever the graph can't vouch
for a change), forced full runs on merge to main scored into the trust
ledger. See `docs/ci/README.md` for why that pattern is defensible.

## Status

Python/pytest is the mature path: method-level selection, per-test tracing,
result caching, speculation, `-k`/`-x` passthrough.

JS/TS via vitest and jest is fully measured (see above): same daemon, same
protocol, same agent surface, with test-file-level selection driven by each
runner's own module graph (jest's is the machinery behind
`--findRelatedTests`; requires jest >= 24). Go is measured too: package-level
selection via the module's own dependency graph, honest parity with
`go test ./...` on edits, big wins on no-ops. Monorepos: `nitro run` at a
uv/pnpm/npm workspace root fans out per package and reruns dependents of a
changed package. Runtime detection: Python markers win, then go.mod, then
vitest config/dependency, then a jest config or package.json mention;
`NITRO_LANG` overrides for mixed repos.

Slow suites work: the per-run timeout defaults to 15 minutes and
`NITRO_TIMEOUT` overrides it. Virtualenv discovery: `NITRO_PYTHON`, then
`$VIRTUAL_ENV`, then `.venv` in the project or git root.

## License

MIT
