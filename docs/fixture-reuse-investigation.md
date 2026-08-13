# Session-fixture reuse across runs: investigated, deferred

**Status (2026-08-13): not shipped, deliberately.** This documents what was
found so the next attempt starts from evidence instead of enthusiasm.

## The idea

Expensive session-scoped fixtures (a database, a spun-up server, a compiled
artifact) are torn down when `pytest.main()` returns and rebuilt on the next
invocation, even inside nitro's warm worker. Caching their VALUES across
invocations would remove the dominant fixed cost for exactly the suites where
nitro's current wins are smallest: DB-backed applications.

## Why it is not a few-hours change

- A fixture value is not content-addressable the way a test selection is. Its
  validity depends on the fixture function's own code (hashable), everything
  it closes over (partially hashable), and the EXTERNAL resource it created
  (not hashable at all: a dropped connection, a mutated schema, a tmpdir
  pytest already deleted). Serving a stale fixture is the false-signal shape
  this project refuses everywhere else.
- Teardown semantics are load-bearing: session finalizers run at session end,
  and keeping a value alive past them means running WITHOUT its cleanup
  guarantees. pytest's fixture machinery does not expose "keep this alive and
  re-enter it later" -- this is internals surgery, versioned against pytest.
- It conflicts with `NITRO_ISOLATE=fork`: a forked child cannot inherit live
  kernel resources (sockets, connections) usefully. The two features would
  need a compatibility story, not just coexistence.

## What the corpus says

On every repo in the current benchmark corpus (click, jinja, boltons, the
fleet set), session-fixture setup is measured noise -- these suites build no
expensive shared state. The payoff exists only for DB/server-backed suites,
none of which are in the corpus yet. Shipping the feature before the corpus
can measure it would violate the project's measured-never-extrapolated rule.

## What would make it real

1. Add two DB-backed OSS repos to the corpus and measure their per-invocation
   fixture cost (expected: several seconds; must be confirmed).
2. Prototype the narrow version first: cache only fixtures explicitly marked
   by the user (`@nitro_persistent` or a config list), keyed on the fixture
   function's block hash, with an unconditional teardown-and-rebuild on any
   cache-key miss and a kill switch. Opt-in, never inferred.
3. Differential-validate against plain pytest on those repos, commit by
   commit, exactly like the selection gate.
