# nitro in CI: the audited-selective pattern

`nitro-ci.yml` in this directory is a copy-in GitHub Actions workflow. What
it gives you and why it is defensible:

## The pattern

- **PR pushes run the impacted subset.** `nitro run --no-daemon --base-ref
  <PR base>` selects from the accumulated dependency graph
  (`.nitro/graph.json`, carried between jobs by the actions cache). A
  focused diff runs its blast radius; a doc-only diff runs ~nothing;
  anything the graph cannot vouch for -- an unknown source file, unknown
  coverage, a broken previous run -- falls back to the FULL suite
  automatically. The fallback is printed, never silent. Two deliberate
  narrowings of that rule: a brand-new test file runs itself (it IS the
  coverage for itself, and it cannot alter what existing tests import),
  and a file whose measured import-time surface is byte-identical after
  the edit (a comment or docstring in an `__init__.py` every test
  imports) does not trigger the fallback -- both still print what they
  selected and why.
- **Merges to main run everything, scored.** `nitro run --no-daemon --all`
  forces a full execution and feeds the trust ledger: a full run whose
  failures were all already known increments `verified_full_runs` --
  accumulating, checkable evidence that PR-time selection has not hidden a
  failure. A NEW failure that PR selection would NOT have run prints a
  `SELECTION ALARM` naming the test. That line is the falsifier: selective
  CI without it is faith, with it is an audited claim.

## What this is worth

Per-commit fleet measurements (see ../benchmarks.md) show
real-commit selective runs typically executing a small fraction of the
suite, with the fallback bounding the worst case at exactly what CI costs
today. The win scales with suite size: a 3-second suite gains nothing worth
configuring; a 10-minute suite gains most of the 10 minutes on most PRs.

## Sharp edges, stated up front

- The cache key must stay unique-per-run with a prefix restore key (the
  workflow does this); a static key silently freezes the graph.
- `fetch-depth: 0` matters: `--base-ref` against a shallow clone can't
  resolve the merge base.
- A red `--all` on main with the alarm line is a bug report against nitro's
  selection -- please file it with the printed test id. A red `--all`
  without the alarm is an ordinary broken merge.
- Deploys are out of scope: nitro accelerates the test gate, nothing after
  it.
