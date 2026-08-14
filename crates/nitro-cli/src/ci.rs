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
//! async-locked map of long-lived `WorkerPool`s indexed by project path) and
//! the socket-based `ClientRequest`/`ClientResponse` protocol -- neither of
//! which exists here. What IS reused, and reused directly rather than
//! reimplemented, is everything safety-relevant: `nitrod::persist` for
//! loading/saving `.nitro/graph.json`, every function in `nitrod::run` for
//! turning a diff into a selection and a `WorkerResponse` into an updated
//! graph, and `nitrod::pool` for actually executing the selection. The only
//! genuinely new code below is the one-shot process lifecycle itself (spawn
//! once, run once, shut down) -- there is no warm-reuse, no
//! eviction-on-timeout state machine, and no lock to hold, because there is
//! exactly one caller and it runs exactly once.
//!
//! ## Parallelism here too
//!
//! A large selection is spread over several worker processes by the same
//! `nitrod::pool::WorkerPool` the daemon uses, under the same sizing rules
//! (see that module for the thresholds and for `NITRO_MAX_WORKERS`). This
//! path benefits from it at least as much as the daemon path does: a CI job
//! gets no warm-process advantage at all, so wall clock here is entirely test
//! execution, which is the part a pool actually shortens. Sharing the pool
//! rather than pooling only in the daemon is the same argument that put
//! selection in `nitrod::run`: one implementation, one set of guarantees,
//! for both entry points.
//!
//! ## The result cache here too, and for the same reason
//!
//! A test whose dependency files are byte-identical to a state in which it has
//! already been observed to pass is reported from cache rather than executed.
//! That decision is made by `nitrod::run::plan`, which this path calls -- the
//! same single call site the daemon uses, under the same three rules (never on
//! a fallback selection, never without a content scan, one call site). It is not
//! reimplemented here, and there is deliberately no way for this path to consult
//! the cache differently from the daemon.
//!
//! CI benefits from it directly: a job that re-runs the same commit's tests --
//! a flaky-retry re-run, a re-queued job, a `workflow_dispatch` on an unchanged
//! tree -- finds the restored `.nitro/graph.json` already holding a passing
//! fingerprint for exactly that content and does no work at all. What it does
//! NOT change is the common `--base-ref` shape: git's question is asked without
//! any content scan, so no fingerprint can be computed and every selected test
//! runs for real.

use anyhow::{Context, Result};
use nitro_core::protocol::ClientResponse;
use nitrod::pool::{PoolConfig, WorkerPool};
use nitrod::run::{self, RunPlan};
use std::path::Path;

/// The one-shot path's client boundary: a `--no-daemon` response goes
/// straight to a client too, so it gets the same finalize step
/// `nitrod::server::handle_run` applies (background-resolved announcement,
/// reported-failing update, background-note delivery -- see
/// `run::finalize_client_summary`). Without it, this path would label a
/// standing failure NEW on every repeat run (the label keys off "shown to
/// the client", which would never be recorded) -- and in a graph shared with
/// a local daemon session, background resolutions would never be announced.
/// The extra save persists the update; `persist::save` skips the write when
/// nothing changed.
fn finalize(
    project_path: &Path,
    graph: &mut nitro_core::graph::DependencyGraph,
    mut response: ClientResponse,
) -> ClientResponse {
    if let ClientResponse::RunResult(summary) = &mut response {
        run::finalize_client_summary(graph, summary);
        let _ = nitrod::persist::save(project_path, graph);
    }
    response
}

/// `targets`/`extra_args`/`run_all` mirror the daemon's `RunOptions` exactly --
/// see `nitrod::server`'s doc on that struct. The one-shot path honors them the
/// same way: targets/extra args bypass selection and do NOT advance the
/// baseline; `--all` forces a full run and scores the trust ledger.
pub async fn run(
    project_path: &Path,
    base_ref: Option<&str>,
    targets: Vec<String>,
    extra_args: Vec<String>,
    run_all: bool,
    exit_first: bool,
) -> Result<ClientResponse> {
    let mut graph = nitrod::persist::load(project_path);
    let targeted = !run_all && !(targets.is_empty() && extra_args.is_empty());

    // Same git-facing scan the daemon path uses -- see `nitrod::run`'s module
    // doc. No lock to avoid holding here (there is no lock at all in this
    // one-shot path), but keeping the same two-phase shape (scan, then
    // select) is what makes this literally the same code as the daemon path
    // rather than a lookalike.
    let scan = run::scan_changes(project_path, base_ref).context(run::CHANGED_FILES_SCAN_ERROR)?;
    // Same explanation the daemon attaches -- see `run::changed_files_in`.
    let changed_for_explanation = if targeted || run_all {
        Vec::new()
    } else {
        run::changed_files_in(&scan, &graph)
    };
    let selection = run::select(&scan, &graph);
    // See the daemon's `would_have_run`: the plain selection's impact set, kept
    // (for `--all` only) to judge afterwards whether a new failure was one
    // selection would have missed.
    let would_have_run: Option<std::collections::HashSet<String>> =
        if run_all && selection.fallback_reason.is_none() {
            Some(selection.test_ids.iter().cloned().collect())
        } else {
            None
        };
    // Including the result cache, which `run::plan` owns -- see its doc. A CI job
    // re-running the same commit's tests (a flaky-retry re-run, a re-queued job on
    // an unchanged tree) is exactly the case the cache exists to make free, and it
    // gets it from the same code the daemon does rather than a second
    // implementation. Note the cache is only ever consulted on a plain run: the
    // more common CI shape, `--base-ref`, scans no content hashes and so runs every
    // selected test for real, exactly as it did before this feature existed.
    let (test_ids, fallback_reason, cached_ids) = if run_all {
        (
            None,
            Some("--all: full verified run requested".to_string()),
            Vec::new(),
        )
    } else if targeted {
        let ids = if targets.is_empty() {
            None
        } else {
            Some(targets.clone())
        };
        (ids, None, Vec::new())
    } else {
        match run::plan(selection, &graph, scan.scanned_hashes()) {
            RunPlan::NothingToRun => {
                let response =
                    run::nothing_to_run(project_path, &mut graph, scan.scanned_hashes());
                return Ok(finalize(project_path, &mut graph, response));
            }
            // Nothing left to execute, so no pool is ever spawned -- the one-shot
            // path's version of "no worker round trip at all".
            RunPlan::AllCached(ids) => {
                let mut response =
                    run::all_cached(project_path, &mut graph, scan.scanned_hashes(), ids);
                if let ClientResponse::RunResult(summary) = &mut response {
                    summary.changed_files = changed_for_explanation;
                }
                return Ok(finalize(project_path, &mut graph, response));
            }
            RunPlan::Fallback(reason) => (None, Some(reason), Vec::new()),
            RunPlan::Selective { to_run, cached_ids } => (Some(to_run), None, cached_ids),
        }
    };

    // A fresh, one-shot pool -- no daemon, no `ProjectState`, no reuse across
    // calls. It starts as a single worker and only grows if this selection is
    // large enough to be worth splitting (see `nitrod::pool`), so a small CI
    // diff costs exactly what it did before: one interpreter. `nitro_worker`
    // exits on its own once stdin closes (see `WarmWorker::shutdown`), so
    // there's nothing left running once this function returns.
    // See the daemon path: `-x` modifies the dispatch without entering
    // targeted mode.
    let mut dispatch_args = extra_args.clone();
    if exit_first {
        dispatch_args.push("-x".to_string());
    }
    let mut pool = WorkerPool::spawn(project_path, "nitro")
        .await
        .context(run::WORKER_START_ERROR)?;

    // Same ceiling the daemon applies to its own worker calls (see
    // `nitrod::server::worker_run_timeout`'s doc for why a wedged
    // `nitro_worker` needs one at all). As in the daemon, it bounds the whole
    // batch whether that batch ran on one worker or several.
    let worker_timeout = nitrod::server::worker_run_timeout();
    // Same duration snapshot the daemon takes (see `handle_run_with_options`):
    // recorded per-test timings weigh the partitioner's packing, and CI is
    // where balance pays most -- there is no warm-daemon advantage to hide an
    // uneven split behind.
    let mut pool_config = PoolConfig::from_env();
    pool_config.durations = graph.test_durations().clone();
    let timeout_result = tokio::time::timeout(
        worker_timeout,
        pool.run_tests_with_args(test_ids, &dispatch_args, &pool_config),
    )
    .await;

    let worker_response = match timeout_result {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => {
            // A worker died mid-call (e.g. `read_line` hit EOF). With a pool,
            // its siblings may each still be holding an unread reply, so this
            // drops the whole pool rather than shutting it down gracefully --
            // dropping kills every process in it (`kill_on_drop`), which is
            // both faster and safer here than waiting on stdin EOF from
            // processes whose state is unknown.
            //
            // The same cache wipe the daemon does on this arm, through the same
            // shared helper: a pooled run can have received a real failure from one
            // worker before another failed the call, and that observation must not
            // be lost while a stale passing fingerprint survives on disk for the
            // next job to serve. See `nitrod::run::invalidate_dispatched`.
            //
            // What was dispatched is read off the pool, not from `test_ids`: a
            // fallback run passes `None` and yet is partitioned across workers from
            // a list the pool derives itself, so `test_ids` is not a complete
            // record. Read before the drop, for the obvious reason.
            let dispatched = pool.dispatched().to_vec();
            drop(pool);
            run::invalidate_dispatched(project_path, &mut graph, &dispatched);
            return Ok(ClientResponse::Error {
                message: format!("worker run failed: {e}"),
            });
        }
        Err(_) => {
            // Wedged. Dropping the pool kills its processes
            // (`WarmWorker::spawn` sets `kill_on_drop`), which is the one
            // thing that must NOT be done gracefully: a wedged worker may
            // never reach EOF on its stdin loop, so `shutdown`'s
            // `child.wait()` would hang the very run that just timed out.
            //
            // Cache wipe as above: every dispatched test's outcome is unknown once
            // the call is cancelled, and unknown resolves toward running.
            let dispatched = pool.dispatched().to_vec();
            drop(pool);
            run::invalidate_dispatched(project_path, &mut graph, &dispatched);
            return Ok(ClientResponse::Error {
                message: format!(
                    "worker run timed out after {}s -- the nitro_worker process may be wedged",
                    worker_timeout.as_secs()
                ),
            });
        }
    };

    // The workers answered normally (whether or not the run reports a
    // run-level `error`) -- one command each, one response each, nothing more
    // to send. Shut them down before folding the result into the graph, so a
    // CI job that got this far never leaves a subprocess running regardless of
    // what `apply_run_result` decides below.
    pool.shutdown().await;

    // Same as the daemon path: a targeted run's missing IDs are user-typed
    // targets, surfaced rather than silently self-healed.
    let requested_missing: Vec<String> = if targeted {
        worker_response.missing_test_ids.clone()
    } else {
        Vec::new()
    };

    // `!targeted` is the no-baseline-advance safety hinge -- see
    // `run::apply_run_result`'s doc -- and an `-x` run that stopped early
    // must not advance either (same rule as the daemon path).
    let stopped_early = exit_first && worker_response.results.iter().any(|r| !r.passed || r.flaky);
    let mut response = run::apply_run_result(
        project_path,
        &mut graph,
        worker_response,
        scan.working_tree(),
        fallback_reason,
        cached_ids,
        !targeted && !stopped_early,
    );
    if run_all {
        response = run::score_full_run(project_path, &mut graph, response, would_have_run.as_ref());
    }
    if !requested_missing.is_empty() {
        if let ClientResponse::RunResult(summary) = &mut response {
            summary.missing_targets = requested_missing;
        }
    }
    if let ClientResponse::RunResult(summary) = &mut response {
        if summary.fallback_reason.is_none() {
            summary.changed_files = changed_for_explanation;
        }
    }
    Ok(finalize(project_path, &mut graph, response))
}
