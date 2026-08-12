"""The only Python-side component of Nitro: a persistent worker process that runs
pytest tests on command and reports per-test line coverage back to the Rust daemon
over stdout. All decision logic (which tests to select, the dependency graph) lives
in the Rust daemon -- this module's only job is executing tests and reporting facts.
"""
