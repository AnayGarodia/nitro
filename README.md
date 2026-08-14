# nitro

Fast tests for AI coding agents. A warm Rust daemon keeps your test
environment alive between invocations (Python/pytest and JS/TS via vitest),
combined with test-impact analysis: only run what a change could actually
affect, and when in doubt, run more.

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
| click (1965) | **0.77** | 3.93 | 8.85 |
| jinja (909) | **0.67** | 1.63 | 1.64 |
| boltons (468) | **0.23** | 2.48 | 0.47 |
| no-op re-run (click) | **0.08** | 3.74 | 8.67 |

With speculation on (the daemon pre-runs the likely selection while the
agent is still thinking), a post-edit `nitro run` whose pre-run finished in
time is a sub-100ms cache lookup; measured speculation-arm means were
0.09s (boltons), 0.17s (jinja), 0.88s (click).

**Real-commit walks** (replaying actual git history commit by commit -- the
workload most hostile to selection): across 50 Python repos and 329 valid
commits, nitro is **1.87x** plain pytest on total wall clock (median 1.57x
per commit, 42 repos won, 6 lost -- every loss a sub-3-second suite), and
**2.42x** pytest-testmon (median 1.64x, 33 won, 10 lost). The losses are in
the report, named, with causes.

**TypeScript**: 9/9 repos won. **4.42x** cold `vitest run`, **3.69x**
`vitest run --changed`, and 0.27-0.29s per invocation in the edit loop
(vitest: 0.73-0.85s).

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

## Not just tests: `nitro check`

The same warm-verdict treatment for the project's own static checkers.
`nitro check` runs ruff and mypy (through dmypy, mypy's warm daemon) and
prints one combined verdict -- measured on a mid-size typed repo, 0.25s
where plain incremental mypy takes 1.5s after the same edit. Only checkers
the project has configured itself ever run, and when dmypy cannot honor a
project's mypy config it falls back to plain mypy and says so -- nitro never
silently changes which errors your own tooling would report.

## Install

Two binaries. That is the whole install -- the daemon embeds its own
Python and vitest workers and materializes them per project, so there is no
pip step and nothing to version-match.

```
cargo install --path crates/nitro-cli
cargo install --path crates/nitrod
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

JS/TS via vitest is newer but fully measured (see above): same daemon, same
protocol, same agent surface, with test-file-level selection driven by
vitest's own module graph. jest is supported the same way (selection driven
by jest's own resolver -- the machinery behind `--findRelatedTests` -- and
verified against a warm-worker edit/revert probe), but has no published
benchmark numbers yet. Runtime detection: Python markers win, then vitest
config/dependency, then a jest config or package.json mention; `NITRO_LANG`
overrides for mixed repos.

Slow suites work: the per-run timeout defaults to 15 minutes and
`NITRO_TIMEOUT` overrides it. Virtualenv discovery: `NITRO_PYTHON`, then
`$VIRTUAL_ENV`, then `.venv` in the project or git root.

## License

MIT
