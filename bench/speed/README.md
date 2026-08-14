# Benchmark harness

Simulates a realistic agent session: many repeated test invocations with
incremental diffs between each, not one isolated run -- this is the pattern
where a warm daemon and impact analysis both compound, and a single-run
benchmark would understate the real effect. Three arms measured: plain pytest
(no optimization), pytest-testmon (impact analysis, no warm daemon -- the
headline comparison), and Nitro.

Run: `python session_simulator.py --repo-dir ./fixture-repo --invocations 20`

## Isolation between arms

Each arm runs against its own fresh, isolated copy of the fixture repo
(`tempfile.TemporaryDirectory` + `shutil.copytree`), so one arm's accumulated
edits and persisted state (`.testmondata`, `.nitro/graph.json`) can never leak
into the next. Accumulating edits *within* an arm's own session across its
`--invocations` runs is correct and intentional -- that is the realistic
warm-up pattern being measured -- only *across* arms must state never leak.
Without this, arms measured later in the sequence would start from a dirtier
baseline than arms measured first, and the reported speedup would not be
reproducible.

## Running the "nitro" arm

The "nitro" arm shells out to `nitro run`, which in turn spawns `nitrod` (if
not already running) and a `python3` worker process -- both resolved via
`PATH`, not called by absolute path. For that arm to do anything meaningful:

- The `nitro` and `nitrod` binaries built by this workspace (`cargo build
  --release`, or `--debug`) must be on `PATH`.
- Whatever `python3` resolves to on `PATH` must have `pytest` and
  `pytest-testmon` installed, plus the fixture repo's own runtime/test
  dependencies -- otherwise the "pytest-testmon" arm will fail or silently
  no-op while "plain pytest" happens to work off the ambient interpreter.
  (`nitro_worker` needs no install at all: the daemon embeds its own copy
  and materializes it under `.nitro/` -- see `nitrod::worker`.)

`nitro bench` (the CLI subcommand) takes care of the binary half of this
automatically by prepending its own binary's directory to `PATH` before
shelling out to this script. It does not set up a Python virtualenv for
you -- activate the right one yourself first.
