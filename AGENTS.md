# AGENTS.md

Instructions for coding agents working in this repo.

## Working on the project

- Rust workspace: `cargo build` / `cargo test` / `cargo fmt` / `cargo clippy` at the workspace root builds/tests all three crates (`nitro-core`, `nitrod`, `nitro-cli`).
- Python worker: `cd python && pip install -e ".[dev]" && pytest tests/`.
- `crates/nitro-core/src/graph.rs` is the single most correctness-critical file in the project. The safety invariant -- never skip a test the graph isn't confident about -- has explicit tests (`an_unknown_changed_file_forces_every_known_test_to_run`, etc.). Any change to selection logic must keep those passing and add new cases for whatever new behavior is introduced, not just extend the happy path.
- `bench/correctness/run_validation.py` is the actual release gate, not a CI unit test -- it validates zero false negatives against a real corpus with real git history. Run it before claiming any release ready, and expect it to occasionally surface real findings that need fixing in `graph.rs`, not just green output.
- `bench/speed/session_simulator.py` is the speed claim's evidence. The headline number is Nitro vs. pytest-testmon specifically (not vs. plain pytest) -- that's the number that isolates the warm-daemon's real contribution.
- Only `python/nitro_worker` is Python. All decision logic (the dependency graph, test selection, the safety invariant) lives in Rust in `nitro-core` -- don't let logic leak into the Python worker beyond "run these tests, report what happened."

## Verifying your own work

Unit tests cover graph logic, diff parsing, and protocol serialization in isolation. They do NOT prove the full daemon<->worker<->CLI chain works -- after any change touching `crates/nitrod/src/server.rs` or `crates/nitro-cli/`, run a manual smoke test against a real fixture Python project and read the actual output: `git init` a temp dir with a module + test, `nitro init`, `nitro run` twice (first = full-suite fallback, second = `0 selected`), edit the module and confirm the selective run catches it. (The plan document's Task 8 smoke test predates the shipped hook mechanism -- hooks DENY with a translated suggestion; they cannot rewrite commands -- so follow this paragraph, not the plan's.)
