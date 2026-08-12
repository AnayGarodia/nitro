//! `nitro run --no-daemon`: the same impact-analysis + test-selection +
//! execution flow as the warm-daemon path in `daemon.rs`, but without a
//! `nitrod` process, the Unix socket, or any keep-alive worker at all.
//!
//! ## Why this exists
//!
//! nitro's usual speed win comes from `nitrod` keeping a `nitro_worker`
//! Python subprocess warm across many invocations within one agent session --
//! interpreter startup and import cost is paid once, not per invocation. CI
//! runners don't have that shape: a job gets a fresh VM/container, runs once,
//! and the whole machine is gone. There is nothing to keep warm, so trying to
//! start a daemon for a single `nitro run` would only add the daemon's
//! startup cost with no warm-reuse to amortize it against.
//!
//! What CI *can* still benefit from is impact analysis itself: skipping tests
//! the diff can't have affected. That only requires `.nitro/graph.json` (the
//! dependency graph nitro accumulates from coverage across prior runs) to be
//! available at the start of the job -- which a CI cache action (e.g. GitHub
//! Actions' `actions/cache`) can restore -- and saved back at the end so the
//! next job's cache has it. This mode is exactly that: load the graph from
//! disk, select, run once, save the graph, exit. No daemon required, and
//! `--no-daemon` works identically whether or not one happens to be running
//! (it never touches the socket either way).
//!
//! ## CI usage pattern
//!
//! ```yaml
//! - uses: actions/cache@v4
//!   with:
//!     path: .nitro/graph.json
//!     key: nitro-graph-${{ github.run_id }}
//!     restore-keys: nitro-graph-
//! - run: nitro run --no-daemon --base-ref ${{ github.event.pull_request.base.sha }}
//! ```
//!
//! The key MUST be unique per run (e.g. `github.run_id`), with a shared
//! prefix on `restore-keys` -- not a single static key. `actions/cache` is
//! immutable per exact key: a cache hit on an exact key skips the save step
//! entirely, so a static key would let run 1 save the graph and every run
//! after it restore that same graph forever, never saving the updated one.
//! `restore-keys` still finds the most recent prefix match to restore from,
//! and the always-unique `key` guarantees this run's save actually happens,
//! which is what lets coverage keep accumulating across jobs. On a cold cache
//! (no `.nitro/graph.json` yet, e.g. the very first CI run for a project, or
//! no prefix match), this behaves exactly like the daemon path does for a
//! fresh project: every file is unknown to an empty graph, so the
//! safety-invariant fallback fires and the whole suite runs once, seeding
//! the graph that gets cached for next time.
//!
//! `--base-ref` is expected to be the far more common case in CI than the
//! no-`--base-ref` (working-tree-hash) path -- comparing the PR's branch
//! against its base is the question a CI job usually wants answered. Both are
//! supported, with identical semantics to the daemon path, because both are
//! implemented by literally calling the same `nitrod::run` functions the
//! daemon path calls (see that module's doc for why that sharing is
//! load-bearing).
//!
//! ## Why this can't just reuse `handle_run_with_timeout`
//!
//! That function is written against `nitrod::server`'s `ProjectState` (an
//! async-locked map of long-lived `WarmWorker`s indexed by project path) and
//! the socket-based `ClientRequest`/`ClientResponse` protocol -- neither of
//! which exists here. What IS reused, and reused directly rather than
//! reimplemented, is everything safety-relevant: `nitrod::persist` for
//! loading/saving `.nitro/graph.json`, and every function in `nitrod::run`
//! for turning a diff into a selection and a `WorkerResponse` into an updated
//! graph. The only genuinely new code below is the one-shot worker
//! orchestration itself (spawn once, run once, shut down) -- there is no
//! warm-reuse, no eviction-on-timeout state machine, and no lock to hold,
//! because there is exactly one caller and it runs exactly once.

use anyhow::{Context, Result};
use nitro_core::protocol::ClientResponse;
use nitrod::run::{self, RunPlan};
use nitrod::worker::WarmWorker;
use std::path::Path;

pub async fn run(project_path: &Path, base_ref: Option<&str>) -> Result<ClientResponse> {
    let mut graph = nitrod::persist::load(project_path);

    // Same git-facing scan the daemon path uses -- see `nitrod::run`'s module
    // doc. No lock to avoid holding here (there is no lock at all in this
    // one-shot path), but keeping the same two-phase shape (scan, then
    // select) is what makes this literally the same code as the daemon path
    // rather than a lookalike.
    let scan =
        run::scan_changes(project_path, base_ref).context("failed to compute changed files")?;
    let selection = run::select(&scan, &graph);
    let (test_ids, fallback_reason) = match run::plan(selection) {
        RunPlan::NothingToRun => {
            return Ok(run::nothing_to_run(
                project_path,
                &mut graph,
                scan.scanned_hashes(),
            ))
        }
        RunPlan::Fallback(reason) => (None, Some(reason)),
        RunPlan::Selective(ids) => (Some(ids), None),
    };

    // A fresh, one-shot worker -- no daemon, no `ProjectState`, no reuse
    // across calls. `nitro_worker` exits on its own once stdin closes (see
    // `WarmWorker::shutdown`), so there's nothing left running once this
    // function returns.
    let mut worker = WarmWorker::spawn(project_path)
        .await
        .context("failed to start worker")?;

    // Same ceiling the daemon applies to its own worker calls (see
    // `nitrod::server::WORKER_RUN_TIMEOUT`'s doc for why a wedged
    // `nitro_worker` needs one at all).
    let timeout_result = tokio::time::timeout(
        nitrod::server::WORKER_RUN_TIMEOUT,
        worker.run_tests(test_ids),
    )
    .await;

    let worker_response = match timeout_result {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => {
            // The process died mid-call (e.g. `read_line` hit EOF). It's
            // already gone, so shutting it down is a harmless, fast no-op
            // (`child.wait()` on an already-exited child returns immediately)
            // -- worth doing anyway so nothing is left for the CI job's shell
            // to notice on exit.
            let _ = worker.shutdown().await;
            return Ok(ClientResponse::Error {
                message: format!("worker run failed: {e}"),
            });
        }
        Err(_) => {
            // Wedged. Same call as the daemon path makes for the same reason
            // (see `server.rs`'s timeout arm): there is no way to safely kill
            // it from here (`WarmWorker` has no `kill_on_drop`), so it is left
            // alone rather than risking corrupting a response that might
            // still land. A CI job hitting this is about to exit anyway, so
            // the leaked process does not outlive the job.
            return Ok(ClientResponse::Error {
                message: format!(
                    "worker run timed out after {}s -- the nitro_worker process may be wedged",
                    nitrod::server::WORKER_RUN_TIMEOUT.as_secs()
                ),
            });
        }
    };

    // The worker answered normally (whether or not it reports a run-level
    // `error`) -- one command, one response, nothing more to send. Shut it
    // down before folding the result into the graph, so a CI job that got
    // this far never leaves the subprocess running regardless of what
    // `apply_run_result` decides below.
    let _ = worker.shutdown().await;

    Ok(run::apply_run_result(
        project_path,
        &mut graph,
        worker_response,
        scan.scanned_hashes(),
        fallback_reason,
    ))
}
