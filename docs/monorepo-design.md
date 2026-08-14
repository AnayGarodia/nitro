# Monorepo / workspace mode (task #196)

## The gap

Today the daemon keys everything on the invocation directory. In a workspace
(uv workspace, pnpm workspace, package.json `workspaces`), that means:

- An agent at the workspace ROOT gets one "project" whose pytest/vitest run
  may not collect every member package correctly (per-package configs,
  rootdirs, environments).
- An agent inside `packages/app` gets correct runs for `app`, but an edit to
  `packages/lib` is invisible: `lib`'s daemon state is separate, and `app`'s
  coverage may never have traced `lib`'s files (different process, different
  run). Cross-package impact is exactly the case a monorepo exists for.

## Design: fan-out over member packages, not a merged graph

The daemon already holds a map of independent (project → worker pool +
graph) entries. Workspace mode composes them instead of inventing a new
graph shape:

1. **Detect the workspace** at request time from the invocation directory's
   git toplevel: `[tool.uv.workspace].members` in the root `pyproject.toml`,
   `pnpm-workspace.yaml` `packages:`, or `package.json` `"workspaces"`.
   Member globs resolve to package directories. No manifest → exactly the
   current single-project behavior (zero change for the 99% case).
2. **Scan once at the root**, then map each changed file to the member
   package that contains it (longest-prefix match).
3. **Affected set = packages with changed files + the reverse closure of
   DECLARED dependencies** (each member's manifest names its workspace
   deps; dependents are the packages that could import the change). The
   declared-dep closure is the sound stand-in exactly where the tracer is
   blind: package B's tests never traced package A's files because they run
   in different processes/venvs.
4. **Run each affected package through the existing per-package machinery**
   (its own graph, worker pool, selection). Inside a package the normal
   trace-based selection narrows as usual; the package-level closure only
   decides WHICH packages get a run.
5. **Aggregate** per-package results into one summary, per-package sections,
   worst verdict wins the exit code.

## Safety invariant, workspace form

The file-level rule (unknown → run more) lifts to packages:

- A changed file belonging to NO member package (root `pyproject.toml`,
  shared `conftest.py`, CI config, lockfiles) affects ALL packages.
- A package whose manifest can't be parsed is treated as depending on
  everything and depended on by everything.
- Dependency edges are the DECLARED ones; we never narrow a package away
  because "coverage never crossed the boundary" — absence of cross-package
  trace evidence is blindness, not proof of independence.

## What deliberately stays out of v1

- **Merged cross-package trace graph.** In a uv workspace all members share
  one root venv with editable installs, so a package's coverage CAN contain
  another package's source paths. Using that to narrow BELOW the declared
  closure is a future optimization; v1 uses in-package traces for
  in-package narrowing only.
- **Parallel package runs.** Packages are independent, but v1 runs them
  sequentially: the pool already parallelizes within a package, and
  sequential keeps the lock story unchanged.
- **Cargo/Go workspaces.** No Python/JS runtime, out of scope until #198.

## Interpreter/runtime notes

- uv workspaces share one `.venv` at the root; `python_interpreter` already
  falls back to the git toplevel's `.venv`, so member-package workers get
  the right interpreter with no new code.
- JS workspace members resolve node_modules through the root; per-package
  vitest/jest workers already work when spawned in the package dir.
- Mixed workspaces (Python + JS members) fall out for free: worker kind is
  detected per package.

## E2E targets

- Python/uv: pydantic-ai (root `[tool.uv.workspace]`, members with their own
  tests) or a synthetic 3-member workspace with a declared lib→app edge
  (deterministic, fast — the synthetic one is the committed e2e; the real
  repo is the manual soak).
- JS/pnpm: a small pnpm workspace with two packages where one imports the
  other.

The committed e2e must pin: (a) edit in `lib` selects `app`'s tests via the
declared closure even with no cross-package trace evidence; (b) edit in a
file outside every member runs all packages; (c) a plain single-package
repo is byte-identical to today's behavior.
