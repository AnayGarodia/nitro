# Blind test-runner evaluation (headless Claude Sonnet, 2026-08-14)

Evaluator: a fresh headless Claude session (Sonnet), no context from nitro's
development, instructed to trust only its own measurements and be blunt.
Repos: /tmp/nitro-fleet/click (Python/pytest) and /tmp/nitro-ts-corpus/zustand
(TS/vitest). Binary: nitro main at 97fc2f5.

## Short verdict (evaluator's own words)

- **Click (Python)**: use plain `pytest`. `pytest-testmon` is broken out of the box on this Python 3.14 stack (crashes without an undocumented `COVERAGE_CORE=ctrace` workaround) and even patched was consistently slower than plain pytest with no real selective-speed win. `nitro` has genuinely excellent bisected causal attribution ("this edit provably caused this failure") but its default bare `nitro run`/`nitro impact` is not safe -- I reproduced a confirmed **false green** (a real, still-broken failure shown once, then silently hidden as "0 failed" on the next identical, unfixed run) and repeated "0 file(s) changed" reports on real, `git diff`-visible edits. Only `nitro run --base-ref HEAD` was reliably correct.
- **Zustand (TypeScript)**: `nitro` (with `--base-ref`) and `vitest run --changed` were both good; vitest's `--changed` was completely reliable and stateless (never wrong all session), nitro was faster and occasionally more precise but carried the same default-mode trust caveats confirmed in click.
- **Overall**: plain full-suite runners never lied to me. testmon is actively bad here. nitro is the most powerful tool but only trustworthy when explicitly pinned to `--base-ref`; used the way its own `--help` text presents it (bare `run`/`impact`), it will occasionally tell you broken code is fine.

## Timing table -- click (Python, 1965 tests)

| Scenario | pytest | pytest --testmon (patched) | nitro run --all | nitro run (selective) |
|---|---|---|---|---|
| Cold baseline | 4.19s | 9.28s | 6.30s | -- |
| Edit 1 (broad, formatting.py) | 3.98s | 9.86s (full rerun) | 5.54s | 0.03s served / 0.93s blocking; but impact said "0 changed" (trust finding) |
| Edit 2 (narrow, _textwrap.py) | 4.19s | 10.15s (still full) | -- | 0.93s, correct 254/1965 |
| Edit 3 (narrow, _compat.py) | 3.97s | 8.99s (still full) | 4.57s | inconsistent (trust findings) |
| No-op rerun | 3.99s | 9.01s (still full pass) | -- | 0.03s |
| Deliberate bug | 4.41s, 16 failed | 9.88s, 16 failed | -- | state-dependent (trust findings) |

testmon never beat plain pytest once; its own sqlite showed edit 2 affects
254/1965 tests yet every run executed all 1965 (open broad diff dominates).

## Timing table -- zustand (TS, 13 files / 224 tests)

| Scenario | vitest run | vitest run --changed | nitro run |
|---|---|---|---|
| Cold baseline | 4.47s | 0.91s (0 tests, correct) | 3.34s (--all, cold) |
| Edit 1 (narrow, shallow.ts) | 3.30s | 1.84s, correct 2 files | 0.03s, correct 2/13 |
| Edit 2 (broad, vanilla.ts) | 3.30s | 3.63s, 13/13 | 0.04s, 12/13 (more precise: skipped a type-only test file) |
| Edit 3 (narrow, stacked) | 3.18s | 3.44s, 13/13 | 0.03s, 7/13 (attribution dropped still-open edits from the label) |
| No-op | 3.27s | 2.95s (reruns open diff) | 0.03s, 0 selected |
| Deliberate bug | 3.27s, 2 failed | 3.31s, 2 failed | 2 selected / 1 failed; -v gives full stack |

## Trust findings (the important part)

1. **Confirmed false green (click)**: bare `nitro run` reported
   `61 selected, 0 passed, 61 failed` (click's own order-dependence bug in
   test_echo_via_pager.py: fails as a subset, passes in a full run), then on
   the very next `nitro run` with zero code changes reported
   `0 selected, 0 passed, 0 failed`, exit 0. The subset failures were still
   reproducible the whole time. A real still-present failure surfaced once
   and was silently hidden afterward.
2. **Bare `nitro impact`/`nitro run` are a consumable delta, not a git
   diff**: after a real uncommitted edit, `nitro impact` reported
   "0 file(s) changed" the majority of the time (7+ reproductions) because
   the daemon's watcher/speculation had already "seen" the change.
   `--base-ref HEAD` was correct every single time, but it is not the
   default and --help does not warn about the statefulness.
3. **testmon coexistence corrupts attribution**: with .testmondata-shm/-wal
   present in the tree, nitro fell back to run-all and labeled 16 brand-new
   failures from a just-introduced bug as "(already failing before this
   change)" -- telling an agent to disregard a regression it just caused.
   Without the WAL files, the same bug was correctly attributed with
   "reverting this change provably fixes it".
4. General hazard (not nitro-specific): click's pager tests fail 61/61 as
   any subset under ANY selective runner including plain file-scoped pytest;
   nitro at least prints an order-dependence warning, the others say nothing.

## Praised

- Machine-verified causal attribution ("reverting this change provably
  fixes it") -- called "genuinely more useful than what pytest/vitest give
  you", unique among the tools tested.
- Background speculation (results often ready in ~30ms by the time the
  agent's next call arrives; ~0.9s blocking worst case for a 254-test
  subset) -- "a legitimate, useful idea unique to nitro".
- On zustand, nitro was more precise than vitest's own --changed.
- `nitro stop`/cleanup "worked cleanly every time".

## Evaluator's ranked verdicts

Click: 1. plain pytest; 2. nitro pinned to --base-ref + periodic --all;
3. testmon (not recommended). Zustand: 1. nitro with --base-ref;
2. vitest --changed; 3. vitest full.

## Evaluator's conclusion (verbatim)

Plain full-suite runners (pytest, vitest) never lied to me once, in either
repo, all session. pytest-testmon is actively bad in this environment --
broken without an undocumented workaround, and slower than doing nothing
clever even once fixed. nitro is the most interesting tool of the three,
with real, useful ideas (background speculation, machine-verified causal
attribution) that neither pytest nor vitest have -- but its default,
unqualified invocation is not safe for an agent doing iterative
development: it produced a confirmed false green, it mislabeled genuine new
regressions as pre-existing under an easy-to-hit coexistence condition, and
its "impact preview" reported "0 file(s) changed" for real edits more often
than it reported them correctly. Pin every nitro call to `--base-ref` and
verify periodically with `--all` -- used any other way, it will
occasionally tell you your broken code is fine.

## Postscript (2026-08-14, same day)

All three trust findings above are fixed on main (commits 374b685 and the
follow-up wiring the same client boundary into `nitro run --no-daemon`), and
each was re-probed live on the same click clone with the fixed binary,
reproducing the eval's exact sequences:

1. False green: the 61 pager-subset failures, cleared by a background idle
   verification, now produce `RESOLVED: 61 previously-reported failure(s)
   now pass, verified by a background run` (with a `nitro bisect-order`
   hint) on the next bare run -- announced exactly once, never a silent
   0/0/0.
2. Consumable delta: after a real consumed edit, bare `nitro impact` now
   prints what the background run already did ("the daemon already reacted
   to your last edit in the background (src/click/_textwrap.py): 254
   test(s), 0 failed") plus the delta-semantics explainer and the
   `--base-ref HEAD` pointer; run/impact `--help` documents the semantics.
3. testmon coexistence: `.testmondata-shm`/`-wal` no longer trip the
   fallback (the scan exclusion is now a prefix match), and the
   "(already failing before this change)" label now keys off what the
   CLIENT was shown, not what the daemon learned in the background -- a
   brand-new failure a speculative pre-run discovered first is labeled NEW
   with full attribution ("appeared with your change to ...; reverting this
   change provably fixes it"), verified with the WAL files present.

The mechanism: the daemon's knowledge (`failing_tests`) and what the client
has been shown (`reported_failing`, new, persisted) are now separate state,
reconciled only at the client boundary.
