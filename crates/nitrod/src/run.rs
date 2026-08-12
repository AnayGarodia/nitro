//! The change-detection -> selection -> graph-update pipeline shared by every
//! caller that runs tests through a `DependencyGraph`: `server::handle_run_with_timeout`
//! (the warm-daemon path, talked to over the Unix socket) and `nitro-cli`'s
//! `nitro run --no-daemon` (the one-shot CI path, no daemon or socket involved
//! at all).
//!
//! This module exists so those two callers can never silently diverge on the
//! safety-critical part of nitro: what counts as "changed", and what a set of
//! changed files selects. Both paths call the exact same functions here,
//! which call the exact same `nitro_core::diff` and `nitro_core::graph`
//! primitives -- there is no second implementation to keep in sync, and
//! `graph.json` written by one path is read and interpreted identically by
//! the other (see `nitrod`'s integration tests, and `nitro-cli`'s
//! `daemon_and_ci_paths_produce_interchangeable_graphs` test).
//!
//! What is deliberately NOT here: anything about how test IDs actually get
//! run (spawning a worker, timeouts, retrying/evicting a wedged process). The
//! daemon keeps a `WarmWorker` alive across many calls under an async lock;
//! the CI path spawns a fresh one-shot `WarmWorker` and shuts it down after
//! one call. Those orchestration shapes are different enough, for different
//! enough reasons, that forcing them through one shared function would just
//! push the daemon's async-lock/timeout/eviction concerns onto the one-shot
//! path for no benefit. Everything upstream (what changed, what that
//! selects) and downstream (how a `WorkerResponse` updates the graph) of that
//! split IS shared, via this module.

use nitro_core::graph::{DependencyGraph, SelectionResult};
use nitro_core::protocol::{ClientResponse, RunSummary, WorkerResponse};
use std::collections::HashMap;
use std::path::Path;

/// What "changed" means for one invocation. See `nitro_core::diff`'s module
/// comment for why there are two different questions depending on whether the
/// caller named a `--base-ref`: `--base-ref` asks git directly, no-`--base-ref`
/// asks "changed since nitro's own last run" via per-file content hashes,
/// because the working tree vs. the git index is the wrong comparison for a
/// session with no commits in between.
pub enum ChangeScan {
    /// No `--base-ref`: the full current working-tree hash scan. A caller that
    /// goes on to actually run tests must persist this back onto the graph
    /// (`DependencyGraph::record_file_hashes`) once -- and only once -- the run
    /// actually completes, so the NEXT invocation's diff is against these exact
    /// contents.
    WorkingTree(HashMap<String, String>),
    /// `--base-ref <ref>`: git's own answer, already resolved to a file list.
    BaseRef(Vec<String>),
}

impl ChangeScan {
    /// `Some` only for the no-`--base-ref` path -- see the `WorkingTree`
    /// variant's doc for what a caller must do with it once a run completes.
    pub fn scanned_hashes(&self) -> Option<&HashMap<String, String>> {
        match self {
            ChangeScan::WorkingTree(hashes) => Some(hashes),
            ChangeScan::BaseRef(_) => None,
        }
    }
}

/// Runs the git-facing half of change detection: either a full working-tree
/// hash scan, or `git diff --name-only <base_ref>`. Nothing else -- in
/// particular this never touches a `DependencyGraph`, so a caller that wants
/// to avoid holding a lock across this I/O (`server::handle_run_with_timeout`
/// does, deliberately -- see its own comment) can call this before acquiring
/// one.
pub fn scan_changes(project_path: &Path, base_ref: Option<&str>) -> anyhow::Result<ChangeScan> {
    match base_ref {
        None => Ok(ChangeScan::WorkingTree(
            nitro_core::diff::hash_working_tree(project_path)?,
        )),
        Some(base) => Ok(ChangeScan::BaseRef(nitro_core::diff::changed_files(
            project_path,
            Some(base),
        )?)),
    }
}

/// Turns a `ChangeScan` into the graph's selection for it. Pure/in-memory (no
/// I/O), so unlike `scan_changes` there is no reason to call this before
/// acquiring whatever lock guards `graph`.
pub fn select(scan: &ChangeScan, graph: &DependencyGraph) -> SelectionResult {
    let files = match scan {
        ChangeScan::WorkingTree(current) => {
            nitro_core::diff::changed_files_since_hashes(graph.file_hashes(), current)
        }
        ChangeScan::BaseRef(files) => files.clone(),
    };
    graph.impacted_tests(&files)
}

/// What a `SelectionResult` means for the caller to actually do next.
pub enum RunPlan {
    /// Every changed file was already known to the graph, and none of them
    /// are covered by any known test. Nothing needs to run, but see
    /// `nothing_to_run` for why the graph may still need a write.
    NothingToRun,
    /// The safety invariant fired: run every known test. Carries the reason,
    /// which callers must surface (`RunSummary::fallback_reason`) rather than
    /// let a fallback run look like an ordinary selective one.
    Fallback(String),
    /// Run exactly these test IDs.
    Selective(Vec<String>),
}

/// Classifies a `SelectionResult` into what the caller should do. Shared so
/// "empty selection with no fallback means nothing to run, not run
/// everything" and "a fallback reason means run everything, not just the
/// (possibly empty) `test_ids` list" are decided identically by every caller
/// -- see `nitro_core::graph::DependencyGraph::impacted_tests`'s own doc for
/// why those two are different outcomes, not the same one.
pub fn plan(selection: SelectionResult) -> RunPlan {
    if let Some(reason) = selection.fallback_reason {
        RunPlan::Fallback(reason)
    } else if selection.test_ids.is_empty() {
        RunPlan::NothingToRun
    } else {
        RunPlan::Selective(selection.test_ids)
    }
}

/// Builds the response for `RunPlan::NothingToRun`, recording the pre-run
/// hash scan first if there is one to record.
///
/// Reaching this means every changed file was already in `known_files` (an
/// unknown one would have produced `RunPlan::Fallback` instead), so nitro has
/// confident coverage information for all of them and simply knows that no
/// currently-known test covers any of them. Leaving their hashes stale would
/// keep re-reporting those files as changed on every future run -- the
/// never-resetting growth this whole hash mechanism exists to fix.
///
/// Skips the disk write when nothing actually moved (the common case: a run
/// with no changes at all), so an idle agent loop -- or a CI job with a warm
/// cache and no diff -- doesn't rewrite `.nitro/graph.json` for nothing.
pub fn nothing_to_run(
    project_path: &Path,
    graph: &mut DependencyGraph,
    scanned_hashes: Option<&HashMap<String, String>>,
) -> ClientResponse {
    if let Some(current) = scanned_hashes {
        if graph.file_hashes() != current {
            graph.record_file_hashes(current.clone());
            let _ = crate::persist::save(project_path, graph);
        }
    }
    ClientResponse::RunResult(RunSummary {
        selected: 0,
        total: graph.known_files().len(),
        passed: 0,
        failed: 0,
        failures: vec![],
        fallback_reason: None,
    })
}

/// Folds a completed `WorkerResponse` into the graph and produces the final
/// `ClientResponse` -- stale-test pruning, coverage recording, hash recording,
/// and the summary counts. Shared by both the daemon path and the one-shot CI
/// path so a project's `.nitro/graph.json` ends up in the exact same shape
/// and gets exactly the same self-healing behavior (see the stale-ID pruning
/// below) no matter which one produced it.
///
/// `scanned_hashes` and `fallback_reason` are threaded through from the
/// `ChangeScan`/`SelectionResult` this run was computed from -- see their
/// respective doc comments for why each is needed here specifically (hash
/// recording must happen only after a run actually completes; the fallback
/// reason must reach the final summary even though it played no further part
/// in running the tests themselves).
pub fn apply_run_result(
    project_path: &Path,
    graph: &mut DependencyGraph,
    worker_response: WorkerResponse,
    scanned_hashes: Option<&HashMap<String, String>>,
    fallback_reason: Option<String>,
) -> ClientResponse {
    // The worker empirically confirmed -- each ID independently, via its own
    // solo `pytest --collect-only <that id>` pass; see nitro_worker's
    // `_run_tests` and `_check_single_id` -- that these specific requested IDs
    // no longer exist in the codebase: a test deleted or renamed since the
    // graph last recorded coverage for it. Prune the confirmed ones and
    // re-save immediately so this heals durably across restarts/future
    // invocations, not just once in memory. Runs regardless of whether
    // `worker_response.error` ends up set below (see `server`'s original
    // comment on this: the retry may have succeeded with only the still-valid
    // IDs, or hit a separate real problem -- either way the confirmed-stale
    // IDs are just as genuinely gone).
    if !worker_response.missing_test_ids.is_empty() {
        for stale_id in &worker_response.missing_test_ids {
            graph.prune_test(stale_id);
        }
        let _ = crate::persist::save(project_path, graph);
    }

    if let Some(err) = worker_response.error {
        // The worker process itself is healthy and answered normally -- this
        // is pytest reporting it could not complete a collect-and-run pass at
        // all, not a transport failure. Report it as an error rather than
        // falling through to a RunResult -- otherwise an empty `results`
        // would be indistinguishable from "nothing needed to run."
        return ClientResponse::Error {
            message: format!("worker run failed: {err}"),
        };
    }

    for result in &worker_response.results {
        if let Some(files) = worker_response.coverage.get(&result.id) {
            graph.record_coverage(&result.id, files);
        }
    }

    // The run completed: pytest collected and ran, and every result is in
    // hand. Only now is it true that nitro has reacted to these file
    // contents, so only now may their hashes be recorded as the baseline the
    // NEXT run measures against -- see `ChangeScan::WorkingTree`'s doc.
    if let Some(current) = scanned_hashes {
        graph.record_file_hashes(current.clone());
    }
    let _ = crate::persist::save(project_path, graph);

    let passed = worker_response.results.iter().filter(|r| r.passed).count();
    let failed = worker_response.results.len() - passed;
    let failures = worker_response
        .results
        .iter()
        .filter(|r| !r.passed)
        .cloned()
        .collect();

    ClientResponse::RunResult(RunSummary {
        selected: worker_response.results.len(),
        total: worker_response.results.len().max(graph.known_files().len()),
        passed,
        failed,
        failures,
        fallback_reason,
    })
}
