# Nitro benchmark report — methodology (drafted while fleet runs)

## Arms

Python (3 arms): plain pytest (cold interpreter per invocation) | pytest-testmon
(COVERAGE_CORE=ctrace pinned — without it testmon silently INTERNALERRORs on py3.14
and reports fake greens) | nitro run (warm daemon, NITRO_WATCH=off so every number
is inline latency, never a pre-run answer).

TypeScript (3 arms): npx vitest run (cold CLI) | npx vitest run --changed=<prev>
(vitest's own impact mode — the incumbent comparator) | nitro run.

## Workloads — two DIFFERENT questions

1. Commit walks (fleet / tsbench / megabench): checkout N real consecutive commits,
   time each arm per commit. Measures the CI-like "what does a real upstream diff
   cost" question. Real commits are large; selection helps least here. This is the
   ADVERSARIAL workload for nitro.
2. Agent loops: one warm tree, 10-12 edit→test cycles with REAL function-body edits
   (statement inserted inside a covered def — NOT the append-a-comment trap), plus
   no-op and revert cycles. This is nitro's actual product workload. Speculation
   measured separately (edit, 3s think-gap, then ask) and labeled as such.

## Honesty rules applied

- All arms share identical trees, venvs, commit sequences. Workers killed between
  repos. One benchmark process at a time (flock), zero dev builds during timing.
- Earlier same-day runs were DISCARDED for: (a) two fleet instances racing and
  killing each other's daemons, (b) fleet measuring a stale binary predating the
  inert-path fix, (c) megabench sharing the machine with cargo builds. Those
  numbers exist in quarantined files and are not cited.
- Repos whose ground truth won't collect/run in our env are SKIPPED and listed;
  they are environment noise, not evidence either way.
- Known residual bias: single machine (M-series mac), single Python (3.14), vitest 4.
- Selection-safety asymmetry to disclose: the inert-path list means a suite that
  reads its own README/CHANGELOG under-selects (testmon has the same blind spot);
  NITRO_INERT=off restores strict behavior.
- known-failing re-selection: nitro re-runs standing failures every invocation by
  contract; testmon does not. On red suites this makes nitro look slower while
  doing strictly more verification work. Reported, not hidden.

## Report sections to fill

1. TL;DR table: median/p10/p90 per workload per language.
2. Python commit walks: fleet table (per repo, wins/ties/losses, explicit losers).
3. Python agent loop: per-cycle-kind means + speculation arm.
4. TS commit walks + TS agent loop: same shape.
5. Feature-cost measurements: quarantine retry cost, fork-mode overhead vs warm,
   failing-first time-to-first-red (if measurable), inert-fix before/after (boltons).
6. Limitations & how to reproduce (scripts + shas).

## Run 6 provenance (the run this report cites)

- Binary: release build of the launch candidate (commit recorded in the
  pipeline log's first line as a sha256 prefix of nitrod; the git commit is
  noted beside every table when numbers are filled in).
- Driver: /tmp/nitro-pipeline.sh -- strictly sequential stages, one flock'd
  benchmark process at a time, no dev builds during timing:
  1. Python fleet: 78-repo corpus, real-commit walks, 3 arms.
  2. Python agent loops: boltons, click, jinja (12 cycles each; speculation
     pass separate).
  3. TypeScript bench: 15-repo corpus, commit walks, 3 arms.
  4. TypeScript agent loops: es-toolkit, ky.
- Aggregators: /tmp/nitro-fleetagg.py, /tmp/nitro-tsagg.py.
- Targeted-run passthrough and --all shipped BEFORE this run; both are
  output/dispatch features that bypass selection entirely and are not on the
  measured selective path. The explanation line and CLAUDE.md block landed
  after the previous (discarded) run and are output-only.

RESULTS PENDING -- tables land here when the pipeline completes.

## Run 7 validity addendum

Mid-run (paused for the blind runner-comparison sessions, resumed same
binary), both Python harnesses gained per-arm EXIT CODE recording after a
blind session caught pytest-testmon crashing on Python 3.14 with a
normal-looking "N passed" on stdout (only exit code 3 told the truth), even
with COVERAGE_CORE=ctrace pinned. Rule: rc 0/1 = ran to a verdict; anything
else = that arm's timing is INVALID for comparison and is excluded, with the
exclusion listed. The first 16 fleet repos were measured before the rc
fields existed; each gets one post-hoc testmon validity probe (same venv,
exit code checked) before any testmon comparison is cited for it.

## Run 7 provenance addendum 2 (mixed output-only binaries, disclosed)

The fleet's first 23 repos were measured on the binary at 9446b5d
(641cfb454c4f); the remainder on 58c4cb3 (7a875c350fbd). The diff between
them is the two blind-session presentation fixes only -- speculation label +
executed/cached split in the CLI summary line -- verified by `git diff
9446b5d..58c4cb3 --stat`: no selection, dispatch, worker, or timing-path
code changed. Re-measuring 23 repos over a print-format change would have
cost hours for zero informational value; disclosed here instead.

## Run 7 provenance addendum 3

User-report fix batch ee0de3b (binary e1bc5bb4de4a) landed mid-fleet:
timeout ceiling 120s -> 900s + NITRO_TIMEOUT (no fleet repo approaches
either bound; fleet arm timings unaffected), venv discovery (fleet venvs
are activated explicitly via PATH; resolution order change is a no-op
there), plus CLI/init/impact message changes. As with addendum 2: no
selection or dispatch semantics changed; repos measured before/after this
commit are comparable and the split is disclosed here.
