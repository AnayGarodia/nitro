# Headless-agent feedback sessions — nitro installed, natural tasks

Method: three headless Claude (Sonnet) sessions on real repos with nitro
fully installed the way a user would have it (`nitro init`: hook active,
daemon primed with one baseline run). Each got a natural task -- a planted
bug committed as a plausible upstream commit, or a test-coverage task -- and
was asked afterwards for brutally honest tooling feedback. This is the
follow-up to `agent-testing-behavior-study.md`: that study observed agents
WITHOUT nitro; these sessions measure the experience WITH it, including the
target-passthrough, `--all`, and trust-ledger features that study produced.

Binary under test: commit 665c20b (passthrough + `--all` + ledger), with
0e6bc55 (standing-failure collapse) landing mid-way in response to session 2.

## Session 1 — boltons (Python), planted off-by-one in `parse_int_list`

The agent found and fixed the bug (correctly identifying the planted commit
as the root cause), used a selective run, then `nitro run --all` to certify.

What worked, in its words:

- The hook's deny-and-translate message: "the substitute command was spelled
  out exactly, so the friction cost about 5 seconds, not a real problem."
- The trust ledger: "the kind of transparency that makes me believe the
  selective mode isn't just guessing."
- `--all` discoverability came entirely from the hook message -- the
  translation text is load-bearing, not decoration.

What it wanted:

- Did not fully trust a 1-test selective run to mean "suite is healthy" and
  paid for `--all` anyway. Expected: the confirmation run is a ritual;
  nitro's job is to make it cheap and creditable, not to argue.
- Wants selection to explain itself proactively -- "no visibility into HOW
  impact selection decided '1 selected'" -- it discovered `nitro impact`
  too late. Open item: surface the why (or the impact command) at the
  moment of a small selection, without adding noise to every run.

## Session 2 — click (Python), add edge-case tests for two utils

The agent wrote 9 new tests across two files, iterated on its own mistakes
cheaply against the warm daemon, and finished with `--all`.

What worked:

- "`nitro` blocking raw `pytest` ... ended up being the right call --
  targeted runs came back in a couple seconds instead of the full suite's
  runtime." It passed explicit paths on every run (exactly the behavior the
  study predicted), and passthrough honored them.
- The `previously_failing` annotation was "the single most valuable thing
  here": this sandbox breaks click's 61 pager tests, and the label kept the
  agent from attributing environment damage to its own edit. It still
  independently verified against a stashed clean tree -- "the correct level
  of paranoia" -- which is the trust posture nitro should assume agents have.

What it wanted:

- 61 standing failures printed two lines each, burying the news. FIXED the
  same day (0e6bc55): new failures print first and in full; standing
  failures collapse past five into one count line; `--verbose` lists all.
- Coverage-gap reporting ("these lines in utils.py are uncovered") to scope
  test-writing tasks. Out of scope for a test runner v1; noted.

## Session 3 — hookable (TypeScript/vitest), planted nested-hook bug

The agent root-caused the planted commit, made the one-line fix, verified
both directions (fails on the buggy commit, passes fixed), and certified
with `--all` -- the vitest worker's first full stranger session.

What worked:

- File passthrough on the vitest worker: "`nitro run test/hookable.test.ts`
  correctly scoped to just the one file I asked for -- good, no unwanted
  magic there."
- Output economy: "refreshingly minimal ... no wall of vitest reporter
  noise to scroll past."
- The trust ledger, third session in a row: "the kind of signal that
  actually earns trust in the selection heuristic instead of asking for
  blind faith."
- Verdict: "genuinely faster than raw vitest, and I'd keep using it."

What it wanted:

- Selection explainability AGAIN (sessions 1 and 3, independently): "I'd
  want the 'what counts as impacted' logic to be inspectable (e.g. `nitro
  impact`) so I don't have to double-run full suites just to build trust."
  The vitest hook message did not mention `nitro impact`; fixed alongside
  this write-up. The deeper ask -- explain a small selection at run time --
  stays open.
- Upfront discoverability: "nothing upfront told me this repo had a custom
  runner" -- the deny message is the first contact. Candidate: `nitro init`
  could also drop a line into the repo's CLAUDE.md.
- A "run against a different ref/diff" mode for verifying pre-fix behavior
  -- which exists (`nitro run --base-ref`), but the agent never learned it.
  Discoverability again, not capability.

## What changed because of these sessions

1. Standing-failure collapse in `nitro run` output (0e6bc55).
2. `nitro impact` added to the vitest hook message too -- session 3 never
   learned it existed because only the pytest message named it.
3. Validation that the hook's command-translation text is what makes the
   deny acceptable: all three agents called the redirect fine ONLY because
   the exact substitute command was in the message. It is also every
   feature's sole discovery channel today (`--all`, `impact`, `--base-ref`
   were each learned from it or not at all).
4. Confirmed the trust-story stack works end to end on strangers, in both
   languages: passthrough honors the agent's own targeting, `--all` +
   ledger make the final ritual cheap and auditable (praised unprompted in
   all three sessions), `previously_failing` prevents misattribution. No
   agent distrusted a result nitro reported.

## Open items the sessions produced

- Explain small selections proactively (sessions 1 and 3 -- the one ask
  that recurred). SHIPPED: selective runs print one `selected for changes
  in: ...` line backed by `RunSummary::changed_files`, computed by the same
  helper selection itself uses.
- Upfront discoverability beyond the deny message (session 3). SHIPPED:
  `nitro init` appends a `## nitro` section to the repo's CLAUDE.md
  (runtime-aware, append-only, idempotent).
- Coverage-gap surfacing (session 2) -- adjacent product, still open.
