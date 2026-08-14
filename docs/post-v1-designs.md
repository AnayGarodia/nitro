# Post-v1 designs: jest worker, warm `nitro check`, coverage gaps

Drafted while the final benchmark pipeline runs (no builds during timing).
These are the next three product items after launch, in order.

## 1. Jest worker

Why: vitest covers the modern-Vite half of the JS world; jest is still the
installed base (React Native, older Next.js, most enterprise JS). Same
value proposition, bigger audience.

Shape: a third embedded worker file (`nitro_worker_jest.mjs`) speaking the
identical JSON-line protocol, selected by `detect_worker_kind` when
`jest.config.*` (or a `jest` key in package.json) is present and no vitest
config is. Everything the daemon does stays untouched -- that is the whole
point of the protocol boundary.

Mechanics, mirroring the vitest worker's decisions:

- Test IDs are FILE paths (file-level granularity, same contract).
- Run via `jest --runTestsByPath <files>` through jest's programmatic API
  (`jest-core`'s `runCLI`), imported from the TARGET project's own
  node_modules (worker materialized under `.nitro/`, Node resolution walks
  up).
- Coverage = jest's own module registry per test file if cheaply available;
  otherwise start with `--coverage` collection off and report EMPTY
  import_coverage plus per-file dependency sets from `jest --listTests` +
  the haste module graph. Fallback rule as always: absent coverage means
  the daemon selects MORE, never less.
- The two vitest false-negative traps have jest analogs to check first:
  (a) stale transform cache -- jest caches transforms on disk keyed by file
  content, so content-keyed is safe by construction, VERIFY;
  (b) results leakage across runs -- runCLI returns per-invocation results,
  should be clean, VERIFY with the same warm-break e2e test the vitest
  worker has (the_vitest_worker_selects_precisely_and_detects_a_warm_break).
- `extra_args` refused loudly, exactly like the vitest worker.

Risks: jest's programmatic API is less stable than vitest's `createVitest`;
worker startup (haste map build) is the expensive part and exactly what
staying warm amortizes. Acceptance: the vitest worker's e2e test ported to a
jest fixture passes, plus one real-repo smoke.

## 2. Warm `nitro check` (type checkers)

Why: the behavior study found type checks are part of the agent's
definition of "healthy" (mypy / tsc --noEmit in 2 of 3 sessions), and they
have the same cold-start shape nitro already deletes for tests.

Shape: `nitro check`, daemon-managed long-lived checker per project.

- Python: `dmypy` IS the warm daemon -- nitro shells to `dmypy run` (start
  if absent), which does its own incremental graph. nitro adds: lifecycle
  (idle exit with nitrod), terse output normalization, and the hook
  translating bare `mypy` invocations.
- TS: `tsc --noEmit --incremental` with a persisted `.tsbuildinfo` under
  `.nitro/` gets most of the win without holding a process; a true watch
  process (`tsc -w` parsed) is the v2 if numbers justify it.
- Output contract identical in spirit to `nitro run`: one summary line,
  full detail only for errors, `--json` for agents.
- NOT in the selection graph: type checkers do whole-program analysis;
  nitro does not pretend to know which diagnostics a diff can affect.

Acceptance: measured cold-vs-warm mypy/tsc numbers on two real repos in the
same honest-benchmark format as docs/benchmarks.md.

## 3. Coverage-gap surfacing (from the click feedback session)

Why: the click agent wanted "these lines in utils.py are uncovered" to
scope test-writing tasks. nitro already stores per-test line coverage.

Smallest honest version: `nitro impact --gaps <file>`: for a source file,
list the def-level blocks (pyblocks already computes them) that appear in
NO test's recorded coverage -- the same data the test-gap signal
("NO TEST COVERS src/foo.py") uses, at block granularity. Explicitly
labeled as "recorded coverage, not a coverage.py report": it reflects what
nitro has observed, which is exactly the right scope for "what should I
write a test for next".

Non-goal: line-precise coverage reports; that is coverage.py's product.

## 4. Audited selective CI (the CI/CD product)

What exists: `nitro run --no-daemon --base-ref` + graph.json in the CI cache
(see ci.rs's module doc) already gives impact-selected PR runs with the
full-suite fallback for anything uncertain.

What to add:
- A reusable workflow encoding the trust pattern: selective on PR pushes,
  `--all` on merge to main. The trust ledger + selection_alarm are the audit
  trail that makes selective CI believable -- every merge either confirms
  the selective results or names the miss loudly. Ship as docs + a
  .github/workflows example, not engine work.
- Duration-aware sharding: the graph records duration_ms per test; pack CI
  shards by measured duration (LPT over recorded times) instead of naive
  file splits. Small addition to pool.rs's partitioner, typically 20-40%
  wall-clock cut on multi-job matrices.
- Warm runners: self-hosted / persistent runner pools can keep nitrod alive
  between jobs for local-session economics. GitHub-hosted stays cold; say so.

Scope honesty: nitro accelerates the test gate. Deploys are not nitro's
problem.

## 5. Agent QA stage (separate tool, not nitro)

Evidence from this project's own development: headless agents with natural
tasks found defects no unit test flagged (discoverability gaps, output
noise, misleading flag semantics). Shape that worked, three times over:
built artifact + natural task + no hint of what's under test + blunt
reactions requested afterward; transcript is the artifact. Rules learned:
advisory before blocking (agent findings are judgment, not determinism),
and never let the prompt hint at expected findings -- framing contaminates.
Build as a small standalone GitHub Action later; nitro stays a test runner.

## 6. Duration-aware sharding (task #173)

`partition_test_ids` balances by COUNT with file-atomic grouping (#157
proved function-granularity LPT is a regression: it destroys per-worker
import/collection locality). The upgrade keeps file atomicity and changes
only the packing objective: files are bins weighted by the sum of their
tests' recorded `duration_ms` (graph already stores it; unknown durations
get the per-file mean, unknown files get the global mean -- estimates only
ever mis-balance speed, never correctness). LPT over those weights, both in
the daemon pool and as printable shard lists for CI matrices
(`nitro impact --shards N` is the natural surface). Acceptance: measured
before/after wall clock on click's pooled fallback and one fleet subset; no
selection change whatsoever.

## 7. Speculation widening (task #174)

Today: one slot per project, serves only an exact whole-tree fingerprint
match on a plain run, consumed on claim. The wrong-serve-impossible property
(exact content match or nothing) is non-negotiable; widening only adds
OPPORTUNITIES, never loosens the match:

- Re-arm after claim: the claimed response's post-run tree is the likeliest
  next ask (agent reruns to confirm); immediately speculate again instead of
  waiting for the next edit event.
- Speculate after inline runs too: today only file events trigger pre-runs;
  a completed inline run leaves a known tree state with a warm pool idle.
- Serve targeted subsets from a completed plain speculation: if the stored
  run executed a superset of the requested targets on the identical tree,
  the subset answer is derivable and equally true. Requires filtering the
  stored summary to the targets and keeping the speculative label.

Each step lands separately with the existing wrong-serve regression tests
extended first.
