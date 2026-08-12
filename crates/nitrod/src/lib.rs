//! `nitrod`'s library surface -- the daemon binary (`src/main.rs`) is a thin
//! wrapper around this, and `nitro-cli`'s one-shot CI mode (see
//! `nitro run --no-daemon`) depends on it directly so the two entry points
//! share the exact same graph-persistence and test-selection code rather than
//! each growing their own copy. See `run`'s module doc for why that sharing
//! is load-bearing, not just tidiness.

pub mod persist;
pub mod run;
pub mod server;
pub mod worker;
