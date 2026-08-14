# Correctness validation

This is Nitro's actual release gate, not a nice-to-have: a false negative (a
skipped test that should have run) is a correctness bug, not a performance
tradeoff, and this script is what proves the absence of one across a real corpus
before any release.

Run: `python run_validation.py --corpus-dir ./corpus --repos <git-url-1> <git-url-2>`

For each repo, for each commit after the first: installs `pytest-testmon`
(external tool, never a runtime dependency of Nitro itself -- used here purely as
a comparison oracle), runs the full suite (ground truth), runs `nitro run`, and
fails loudly if any test that the full suite shows failing was NOT included in
Nitro's selected set. A test being *unnecessarily* included (a false positive) is
reported but does not fail validation -- only a false negative does.

## What this script actually does, beyond the summary above

- Clones each repo fresh into `--corpus-dir` (never committed to this repo, and
  never assumed to already exist there).
- Builds one isolated venv per repo (under `<corpus-dir>/.venvs/<repo>`, outside
  the repo's own working tree so it can never interfere with `git diff` /
  `git checkout` on the repo itself) with `pytest`, `pytest-testmon`, the repo's
  own install/test dependencies, and this project's `nitro_worker` Python package
  installed editable from `../../python` relative to this script.
- Walks the last N commits (default 20, oldest to newest) one adjacent pair at a
  time. At each step: checks out the newer commit, runs the full suite directly
  via plain `pytest` (ground truth, deliberately bypassing `nitro` entirely so
  ground truth can never be circular with the thing being validated), runs
  `nitro run --base-ref <older commit> --verbose` (Nitro's real selection and
  results against a warm daemon for that repo), and runs `pytest --testmon`
  (testmon's own incremental selection, primed once at the oldest commit in the
  walked range and left to update its `.testmondata` file incrementally at every
  step after that, exactly like Nitro's own persisted graph warms up across the
  same loop).
- The ONLY thing that fails validation is `full_suite_failures - nitro_failures`
  being non-empty at any commit -- a failing test the full suite caught that
  Nitro's selection did not include. testmon's selection is recorded alongside
  both, for comparison/diagnostic purposes only; it is never itself a pass/fail
  gate, per the design spec's explicit framing that a false positive
  (over-selecting) is tolerable and only a false negative is not.

## A known environment constraint

Unix domain socket paths have a hard OS limit (~104 bytes on macOS/BSD) on the
`sun_path` field, and `nitrod`'s socket lives at
`<project_path>/.nitro/nitrod.sock`. A `--corpus-dir` nested deep under a long
temp/scratch path can push that over the limit and make every `nitro run` call
fail with `path must be shorter than SUN_LEN` before Nitro's logic is even
exercised. Use a short, shallow `--corpus-dir` (e.g. `/tmp/nitro-corpus`), not a
deeply nested one.

## Real findings from running this against real corpora (2026-08-12)

This script found two real, reproducible Nitro-side bugs on its very first
real runs -- exactly what a release gate is for. Neither is a *false negative*
in the strict sense the pass/fail gate checks (a silently skipped failing
test): both are `nitro run` hard-erroring (`ClientResponse::Error`) instead of
completing a selection. That's the *safer* of the two failure modes -- Nitro
refused to guess rather than silently under-selecting -- but both are still
real release blockers, since a `nitro run` that cannot complete is not
meaningfully faster or safer than not having Nitro at all. STATUS: BOTH ARE
FIXED. #1: `nitro_worker` now constructs `Coverage(...)` with
`config_file=False` (see the rationale comment beside it in
`python/nitro_worker/__main__.py`). #2: `DependencyGraph::prune_test` exists
and is driven by the worker's confirmed-stale self-heal (see
`nitro_core::graph` and `nitrod::run::apply_run_result`), with an end-to-end
self-heal test in `nitrod::server`. The paragraphs below are kept as the
original findings record.

**1. Coverage-config isolation (found against `pytest-dev/pluggy`).**
`nitro_worker`'s `_CoverageCollectorPlugin` (`python/nitro_worker/__main__.py`)
constructs `coverage.Coverage(data_file=None, source=[os.getcwd()])` without
`config_file=False`, so coverage.py auto-loads whatever `.coveragerc` /
`[tool.coverage.run]` config the *target* project already has. Pluggy's own
`.coveragerc` sets `include = [...]`, which conflicts with the `source=` we
pass explicitly; coverage.py reports that conflict via
`warnings.warn(..., category=CoverageWarning)`. Pluggy's own `tox.ini` also
sets `filterwarnings = error` for its test suite (a common, reasonable setting
for a well-maintained library), which turns that warning into an unhandled
exception raised from inside `_CoverageCollectorPlugin`'s
`pytest_runtest_protocol` hookwrapper -- crashing pytest's entire run with
`INTERNALERROR` (exit code 3) before a single test result comes back, for
every single commit. Confirmed both preconditions are necessary: removing
`filterwarnings = error` from a checked-out copy of pluggy's `tox.ini` made
the exact same worker invocation complete cleanly with real results.
Reproduce: `echo '{"cmd":"run_tests","test_ids":null}' | python3 -m nitro_worker`
from inside a fresh `pytest-dev/pluggy` checkout with `nitro_worker` installed.

**2. The dependency graph never prunes deleted/renamed tests (found against
`more-itertools/more-itertools`).** `DependencyGraph::record_coverage`
(`crates/nitro-core/src/graph.rs`) only ever *adds* test IDs to
`all_tests`/`file_to_tests`; nothing ever removes one, even after the test it
names is deleted or renamed in a later commit. Walking more-itertools' last 10
commits with a warm daemon (exactly the persistent-across-many-commits use
case Nitro exists for) reproduced this directly: a full run at commit
`5c715d8` recorded coverage for `tests/test_more.py::CallbackIterTests::test_no_result_while_running`
against `more_itertools/more.py`; the very next commit walked, `3a25935`,
deleted that test method outright (confirmed via `git diff`); several commits
later, `237388c` touched `more_itertools/more.py` again, and the graph's
selection for that file still included the now-nonexistent test ID from the
stale coverage record. `pytest` was asked to run a batch of ~590 explicit node
IDs where one no longer resolved (`ERROR: not found: ... (no match in any of
[<UnitTestCase CallbackIterTests>])`), and treats that as a USAGE_ERROR (exit
code 4) for the **entire** batch, not just the missing ID -- so the whole
selective run for that file fails, for every future commit that touches it,
until `.nitro/graph.json` is deleted by hand. Confirmed by isolating the
worker process: replaying the exact same large ID batch in a single fresh
`python3 -m nitro_worker` process (no intervening `git checkout`) succeeds
cleanly, and only reproduces the failure once a `git checkout` past the
test's deletion happens between two `run_tests` calls sent to the *same*
persistent worker process -- i.e. this is specifically about the graph
carrying forward stale coverage records across real commit history, not
about pytest struggling with large batches or about warm-process staleness
in general.

Both follow-ups have since shipped exactly as suggested here:
`config_file=False` on the `Coverage()` constructor for #1, and graph pruning
driven by per-ID positive staleness evidence for #2.

**Fixed during review: ground-truth parsing previously missed `ERROR` lines.**
`full_suite_failures` originally only matched `-ra`'s `"FAILED <id> - ..."`
lines. pytest's `-ra` short summary also emits `"ERROR <id> - ..."` lines for
tests whose setup/collection itself errored (distinct from a normal assertion
failure, e.g. a broken fixture) -- those were invisible to `full_suite_failures`,
so a test that ERRORs in ground truth but gets dropped by Nitro's selection
would not have tripped the gate at all. That's the dangerous direction for a
release gate to be wrong in (too lenient, not too strict) given
`missed = full_failures - nitro_failures` is the entire pass/fail check, so
this was fixed rather than deferred: `full_suite_failures` now has a mirrored
`"ERROR "` branch alongside `"FAILED "`, using the same
`[len(prefix):].split(" - ", 1)[0]` extraction. Verified against a real
constructed pytest repo (a test with a fixture that raises `RuntimeError` in
setup, alongside a normal `assert False` failure) that `-ra`'s output for both
categories is `"<PREFIX> <test_id> - <reason>"`, identical shape for `FAILED`
and `ERROR`; see `task-11-report.md` for the exact repro and the synthetic
gate-logic trace confirming a dropped `ERROR`-category test is now correctly
caught as a false negative.

The corpus repo actually used for the required Step 3 smoke test was
`more-itertools/more-itertools`, not the plan's suggested
`psf/requests-html`: it is small, pure Python, has no network-dependent
tests, installs and runs its ~736-test suite in under 20 seconds, and (unlike
`psf/requests-html`, not evaluated further once this was found) has a large,
real, actively-changing recent commit history well suited to exercising
selective re-runs. `pytest-dev/pluggy` was tried first for the same reasons
and is an equally good candidate in general; it happened to be the repo that
surfaced finding #1 above.

## Timing numbers from this harness are CI-mode numbers

`nitro run --base-ref` is the coarse, file-level CI path: no warm daemon
persistence between commits the way a live agent session has, no speculative
pre-running, and selection without the daemon's accumulated region records.
The wall-clock totals this script prints are diagnostic only -- comparable
across runs of this harness, NOT comparable to (and consistently slower
than) the live `nitro run` numbers in bench/speed or a real agent session.
Correctness is what this harness gates; speed claims come from the live
path.
