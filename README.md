# nitro

Beastly fast tests for AI coding agents. A warm Rust daemon keeps your Python test environment alive between invocations -- no more paying interpreter startup, imports, and `uv` environment resolution on every single test run your agent triggers -- combined with from-scratch test-impact analysis (only run what a change could actually affect).

```
nitro run
```

## Why this is different from pytest-testmon

Testmon already does test-impact analysis well -- it's not what's missing. What's missing is a warm process: an agent invokes its test command dozens of times per session, not occasionally like a human, so the cold-start tax (interpreter + imports + `uv` resolution, paid fresh every single time) dominates as much as which tests run. Nitro's daemon eliminates that tax; testmon-style impact analysis is the second half of the story, built from scratch here rather than depended on (testmon is used only as a correctness oracle during development, see `bench/correctness/`).

## Correctness comes first

A test-impact engine that silently skips a test it should have run is dangerous. `bench/correctness/run_validation.py` is the actual release gate: it proves, against a real corpus with real git history, that Nitro never produces a false negative -- not a claim, a script anyone can run and check for themselves.

## Speed, proven not asserted

`nitro bench` runs a three-arm comparison (plain pytest, pytest-testmon, Nitro) across a simulated realistic agent session. The comparison that matters is Nitro vs. pytest-testmon specifically, since that's the number that isolates the warm daemon's real contribution rather than re-proving impact analysis alone helps.

We're deliberately not printing a headline multiplier here. Early measurement found Nitro's per-test worker overhead eating into the daemon's advantage, traced to two root causes (expensive per-test coverage collection, and test-selection scope that grew unboundedly across an uncommitted session instead of staying scoped to real changes). Both are now fixed, but the comparison hasn't been re-run since, so no multiplier is published yet. Run `nitro bench` against your own workload for a real number.

## Install

Two binaries. That is the whole install -- the daemon embeds its own Python
worker and materializes it per project, so there is no pip step and nothing to
version-match.

```
cargo install --path crates/nitro-cli
cargo install --path crates/nitrod
```

Then, in any project (optional, one time):

```
nitro init   # registers the Claude Code hook that reroutes pytest -> nitro run
nitro run    # first run establishes the baseline
```

`nitro impact` shows what a change would run without running it; `nitro run
--json` gives agents the whole result as one JSON object.

## Status

Python/pytest is the mature path: method-level selection, per-test tracing,
result caching, speculation.

JS/TS via vitest is in early support: same daemon, same protocol, same agent
surface (JSON output, failure attribution, flake quarantine, `nitro impact`),
with test-file-level selection driven by vitest's own module graph. A project
is detected as a vitest project when it has a vitest config or dependency and
no Python markers; `NITRO_LANG=js|python` overrides for mixed repos.

## License

MIT
