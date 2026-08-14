# How coding agents actually run tests — observed, not assumed

Method: three uninstructed headless Claude (Sonnet) sessions on real repos with
natural tasks and full tool-stream capture, plus one earlier dogfood session.
Tasks: fix a planted bug (boltons, Python), add a feature with tests (click,
Python), fix a planted bug (superjson, TypeScript). No test-tooling
instructions of any kind. Streams archived alongside the benchmark data.

## The observed playbook (consistent across all sessions)

1. **Diff first.** Every bug-fix session opened with `git status` / `git diff`
   before running anything. Agents do manual impact analysis from the diff --
   the exact computation nitro's selection automates.
2. **Targeted runs with their own targeting.** First test invocations were
   never the whole suite: `pytest tests/ -k ansi -q`, `pytest
   tests/test_utils/test_style.py -q`, `pytest tests/test_options.py -k "a or
   b"`, `vitest run src/pathstringifier.test.ts src/index.test.ts`. Agents
   arrive with a hypothesis and encode it as a file path or `-k` expression.
3. **Full-suite confirmation before declaring done.** Every session ended with
   an untargeted run ("make sure it's healthy"), and the dogfood session
   explicitly said it wants a full-truth check "I trust unconditionally".
4. **Aggressive output truncation.** Nearly every test command was piped
   through `| tail -N`. Context tokens are a resource agents actively manage;
   verbose runners are a cost even when fast.
5. **Type checks belong to "healthy".** Two of three sessions ran `mypy` /
   `tsc --noEmit` as part of finishing.
6. **Environment friction is real.** One session burned five turns fighting
   PYTHONPATH/site-packages resolution before its tests ran the intended code.

## What this changes about nitro

(Status note, added after the fact: both "(build)" items below SHIPPED --
target passthrough with `-k`/`-x`, and `nitro run --all` with the trust
ledger -- and the hook message now translates the agent's command and names
`nitro impact`. The bullets are kept in their original present-tense form as
the study's record; see docs/agent-feedback-sessions.md for how the shipped
versions tested with fresh agents.)

- **Target passthrough (build).** `nitro run <paths/ids> [-k EXPR]` must run
  the AGENT'S chosen subset on the warm worker. Today the hook denies `pytest
  tests/ -k ansi` and suggests plain `nitro run`, which discards the agent's
  targeting intent -- the observed behavior says that intent exists in nearly
  every first invocation. Passthrough keeps it, at warm speed, and the graph
  still learns coverage from whatever ran.
- **`nitro run --all` (build).** The end-of-task confirmation run is a real,
  universal step; nitro currently offers no way to request it. Doubles as the
  trust ledger: a full run whose failures are all already-known confirms
  selection integrity, and the graph can carry a verified-run counter --
  answering the dogfood agent's "prove your selection on a real diff".
- **Terse output is validated.** Agents tail everything; nitro's two-line
  summary plus complete failure detail is the right economy. Do not add noise.
- **`nitro impact` matches step 1.** The diff-first ritual is the manual
  version of impact; the hook's deny message should mention it.
- **Future: a warm `nitro check`.** Type checkers are part of the agent's
  definition of done and pay cold-start costs nitro already knows how to
  delete. Out of scope for v1; recorded here because the observation was
  unambiguous.
