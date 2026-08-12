//! `nitrod`'s library surface -- the daemon binary (`src/main.rs`) is a thin
//! wrapper around this, and `nitro-cli`'s one-shot CI mode (see
//! `nitro run --no-daemon`) depends on it directly so the two entry points
//! share the exact same graph-persistence and test-selection code rather than
//! each growing their own copy. See `run`'s module doc for why that sharing
//! is load-bearing, not just tidiness.
//!
//! `pool` is public for the same reason `run` is, one layer down: it is how a
//! selection is EXECUTED (across several warm workers when the batch is big
//! enough to earn them), and the CI path benefits from that exactly as the
//! daemon path does, so both drive the same pool rather than only the daemon
//! having one. `worker` stays public because both paths also need the
//! single-worker primitive the pool is built out of.

pub mod persist;
pub mod pool;
pub mod run;
pub mod server;
pub mod worker;
