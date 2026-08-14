# Blind runner comparison — two uninstructed agent evaluations

Method: two headless Claude (Sonnet) sessions, each given a real dev task in
a fresh repo where three runners were installed NEUTRALLY -- no hook forcing
nitro, no CLAUDE.md section, no `.nitro` state, nothing identifying nitro as
this project's tool or the session as an evaluation of it. The framing:
"the team is deciding which runner to standardize on: pytest,
pytest-testmon, nitro. Use all three repeatedly while you work. Rank them
with observed timings. We have no stake in any of them; be blunt."
pytest-testmon got the `COVERAGE_CORE=ctrace` pin it needs on Python 3.14,
so it competed at its best known configuration. All three started cold.

## Verdicts

- jinja (909 tests, planted bug fix): **nitro > pytest > testmon.**
  "Edit-to-run cycles were consistently sub-second and landed on the exact
  right 3 tests for a change buried in filters.py. ... it explains why it
  selected what it selected, which makes it auditable -- I'd trust it more
  than testmon."
- click (1953 tests, ~3s suite, test-writing task): **pytest > nitro >
  testmon.** "This suite runs in ~3 seconds. There is no iteration problem
  to solve." On nitro: "the only one of the two smart runners that actually
  works out of the box ... its node-id/-k/impact modes are pleasant," and it
  independently confirmed the previously-failing labels on click's 61
  order-dependent pager tests were correct. Bottom line: "if the suite grows
  10x ... reach for nitro next."

The split is the honest product boundary: on a 3-second suite nitro's win is
real but not felt; on anything slower, or per-edit, it is. Both sessions
independently rated testmon last.

## What the sessions found about testmon (worth knowing, not gloating)

- jinja: INTERNALERROR on every run under Python 3.14 (a `filename.rsplit`
  IndexError, distinct from the known sysmon-context crash and NOT fixed by
  the ctrace pin) -- while still printing a normal-looking "N passed". Only
  exit code 3 revealed it. The agent: "do not trust it in this environment
  as-is."
- click: silently degraded to reorder-only (never deselects) because the
  repo's `addopts = "-m 'not stress'"` triggers testmon's documented
  `-m` restriction -- making `--testmon` 3x SLOWER than plain pytest with
  zero benefit unless you know to pass `--testmon-forceselect`.

Both harnesses now record per-arm exit codes so a crashed run can never be
cited as a fast timing (see docs/benchmarks.md, run 7 validity addendum).
The report must also note which fleet repos carry `-m` addopts when citing
testmon comparisons.

## The two real nitro findings (both queued, output-only)

1. **Speculation-served responses must say so.** The click agent saw a
   full-suite fallback "complete" in 0.19s -- a speculative pre-run had
   already executed the suite during its think-time and the answer was
   served on an exact tree-state match. The result was real; the
   presentation was indistinguishable from a lie ("physically impossible"),
   and it cost exactly the trust the feature should have earned. One label
   line fixes it.
2. **De-blend executed vs cached in the top line.** "1240 selected, 1240
   passed" with 1179 served from cache reads as overstatement even though
   the cache line below discloses it. The top line will carry both counts.

Both criticisms are about PRESENTATION of honest machinery, not about
wrong results -- consistent with every earlier session: no agent has yet
caught nitro reporting a wrong verdict, and both blind agents independently
verified the claims they doubted and found them correct.
