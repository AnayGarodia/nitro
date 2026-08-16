//! `nitro impact`: answer "which tests would the current changes run" without
//! running anything -- no worker, no pytest, no daemon, and no writes.
//!
//! ## Why this exists
//!
//! An agent planning an edit wants the blast radius BEFORE committing to it:
//! "if I touch this file, what re-runs?" is a planning input, not a test run.
//! `nitro run` answers it as a side effect of executing; this answers it alone,
//! in milliseconds, from the same graph and through literally the same
//! selection code (`nitrod::run::scan_changes` -> `select` -> `plan`), so the
//! prediction and the eventual run can never disagree about what selection
//! means.
//!
//! ## Read-only, structurally
//!
//! This module holds the graph as `&DependencyGraph` from load onward and never
//! calls `persist::save`. A query must be repeatable: asking "what would run"
//! twice in a row has to give the same answer, which it would not if the first
//! ask recorded the scanned hashes and thereby emptied the second's diff. The
//! `run::nothing_to_run`/`run::all_cached` helpers are deliberately NOT reused
//! here for exactly that reason -- both persist as a side effect (correctly, for
//! real runs, so an idle loop stops re-reporting the same files as changed; see
//! their docs). The plan is mapped to a report directly instead.
//!
//! One honesty rule carries over from real runs: `plan`'s safety gates (unknown
//! files, broken last run, missing baseline) surface here as the same
//! `fallback_reason` a real run would report, because "this edit would run
//! everything, and here is why" IS the impact answer in those states -- a
//! narrower guess would be a prediction `nitro run` then contradicts.

use anyhow::{Context, Result};
use nitrod::run::{self, ChangeScan, RunPlan};
use serde::Serialize;
use std::path::Path;

#[derive(Serialize)]
pub struct ImpactReport {
    /// The files whose content differs from the graph's recorded baseline
    /// (or from the `--base-ref`, when one was named).
    pub changed_files: Vec<String>,
    /// Everything the change selects: to-execute plus cache-served.
    pub selected: usize,
    /// How many tests the graph knows about in total, for "12 of 1189" framing.
    pub total_known_tests: usize,
    /// The tests that would actually execute.
    pub would_run: Vec<String>,
    /// Selected, but already known to pass on exactly this content -- a real
    /// run would report them from cache without executing.
    pub cached: Vec<String>,
    /// `Some` when a real run would fall back to running everything, with the
    /// same reason string it would report.
    pub fallback_reason: Option<String>,
    /// Present only when `--shards N` was asked for: the selection's
    /// to-execute tests packed into N duration-balanced groups (LPT over the
    /// graph's recorded per-test timings; see `nitrod::pool::weighted_shards`).
    /// The intended consumer is a CI matrix -- each shard's `tests` list is a
    /// ready-made `nitro run <ids>` argument set. Never present on a fallback
    /// ("run everything" has no meaningful split to print) and never includes
    /// cache-served tests (they cost nothing to "run" anywhere).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shards: Option<Vec<ShardPlan>>,
    /// The last background run (speculative pre-run or idle verification)
    /// the daemon completed since a client last interacted, read straight
    /// from the persisted graph (never cleared here -- impact is read-only).
    /// This is the answer to the recurring "0 file(s) changed after a real
    /// edit" confusion: a bare query measures change since nitro LAST
    /// REACTED to the tree, and a background run reacts.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub background_run: Option<nitro_core::protocol::BackgroundRunNote>,
    /// Changed files that NO known test executes -- the test-gap signal. For
    /// an agent this is often the more important half of the impact answer:
    /// "which tests re-run" says what is protected, this says what is NOT.
    /// A file here means the edit's behavior change is invisible to the
    /// suite; the right next move is usually writing a test, not running
    /// more of the existing ones. Empty until a baseline run has taught the
    /// graph what coverage looks like (an empty graph would put every file
    /// here, which is noise, not signal), and inert paths (docs, CI config)
    /// are excluded for the same reason they are excluded from selection.
    pub changed_files_without_coverage: Vec<String>,
}

#[derive(Serialize)]
pub struct ShardPlan {
    /// Sum of the shard's per-test weights: recorded milliseconds where the
    /// graph has them, the packing's own estimates where it doesn't. An
    /// estimate of relative balance, not a promise of absolute wall clock.
    pub estimated_ms: u64,
    pub tests: Vec<String>,
}

pub fn query(
    project_path: &Path,
    base_ref: Option<&str>,
    shards: Option<usize>,
) -> Result<ImpactReport> {
    let graph = nitrod::persist::load(project_path);
    let scan = run::scan_changes(project_path, base_ref).context(run::CHANGED_FILES_SCAN_ERROR)?;

    let mut changed_files = match &scan {
        ChangeScan::WorkingTree(current) => {
            nitro_core::diff::changed_files_since_hashes(graph.file_hashes(), &current.hashes)
        }
        ChangeScan::BaseRef(files) => files.clone(),
    };
    changed_files.sort();

    let changed_files_without_coverage: Vec<String> = if graph.baseline_established() {
        changed_files
            .iter()
            .filter(|file| {
                !nitro_core::diff::is_presumed_inert(file)
                    && graph
                        .tests_covering(file)
                        .is_none_or(|tests| tests.is_empty())
                    // A measured import record means every test executes this
                    // file's import-time code -- a pure re-export __init__.py
                    // is covered by imports, not invisible to the suite.
                    && !graph.has_import_record(file)
                    // A test file IS the suite; "no test covers your new
                    // test" is noise, not a gap signal.
                    && !nitro_core::graph::is_test_file_path(file)
            })
            .cloned()
            .collect()
    } else {
        vec![]
    };

    // Only meaningful for the bare, consumable-delta question: a --base-ref
    // query is anchored to git and background runs don't move that anchor.
    let background_run = if base_ref.is_none() {
        graph.last_background_run().cloned()
    } else {
        None
    };
    let selection = run::select(&scan, &graph);
    let report = match run::plan(selection, &graph, scan.scanned_hashes()) {
        RunPlan::NothingToRun => ImpactReport {
            changed_files,
            selected: 0,
            total_known_tests: graph.test_count(),
            would_run: vec![],
            cached: vec![],
            fallback_reason: None,
            shards: None,
            background_run: background_run.clone(),
            changed_files_without_coverage: changed_files_without_coverage.clone(),
        },
        RunPlan::Fallback(reason) => ImpactReport {
            changed_files,
            selected: graph.test_count(),
            total_known_tests: graph.test_count(),
            // A fallback runs every known test; naming them individually would
            // bury the one line that matters (the reason), so the list stays
            // empty and `fallback_reason` carries the answer.
            would_run: vec![],
            cached: vec![],
            fallback_reason: Some(reason),
            // A fallback has no list to split; the reason line IS the answer.
            shards: None,
            background_run: background_run.clone(),
            changed_files_without_coverage: changed_files_without_coverage.clone(),
        },
        RunPlan::AllCached(cached) => ImpactReport {
            changed_files,
            selected: cached.len(),
            total_known_tests: graph.test_count(),
            would_run: vec![],
            cached,
            fallback_reason: None,
            shards: None,
            background_run: background_run.clone(),
            changed_files_without_coverage: changed_files_without_coverage.clone(),
        },
        RunPlan::Selective { to_run, cached_ids } => {
            let shard_plans = shards.filter(|&n| n > 1).map(|n| {
                nitrod::pool::weighted_shards(&to_run, n, graph.test_durations())
                    .into_iter()
                    .map(|(estimated_ms, tests)| ShardPlan {
                        estimated_ms,
                        tests,
                    })
                    .collect()
            });
            ImpactReport {
                changed_files,
                selected: to_run.len() + cached_ids.len(),
                total_known_tests: graph.test_count(),
                would_run: to_run,
                cached: cached_ids,
                fallback_reason: None,
                shards: shard_plans,
                background_run,
                changed_files_without_coverage,
            }
        }
    };
    Ok(report)
}

/// `base_ref_used` gates the delta-semantics explainer: a `--base-ref` query
/// already asked the git-anchored question, so "measured since nitro last
/// reacted" would be describing the other mode.
pub fn print_human(report: &ImpactReport, base_ref_used: bool) {
    println!(
        "{} file(s) changed, {} of {} known test(s) impacted",
        report.changed_files.len(),
        report.selected,
        report.total_known_tests
    );
    // "0 changed, 61 impacted" read as a contradiction to a real user. With
    // no changed files, everything selected is the standing-failure set --
    // failures re-run every invocation until they pass, by contract. Say so.
    if report.changed_files.is_empty() && report.selected > 0 {
        println!(
            "  (all {} are previously-failing tests -- a failure stays selected on \
             every run until it passes)",
            report.selected
        );
    }
    // The delta-semantics explainer (a real blind evaluation read "0 file(s)
    // changed" on a genuine uncommitted edit as broken, 7+ times): a bare
    // query measures change since nitro LAST REACTED to the tree -- and the
    // daemon's background pre-runs react. Name what already happened, and
    // point at the git-anchored question for anyone who meant that instead.
    if report.changed_files.is_empty() && !base_ref_used {
        if let Some(note) = &report.background_run {
            if note.run_all {
                println!(
                    "  the daemon already verified this tree in the background: full suite, \
                     {} test(s), {} failed",
                    note.selected, note.failed
                );
            } else {
                println!(
                    "  the daemon already reacted to your last edit in the background{}: \
                     {} test(s), {} failed",
                    if note.changed_files.is_empty() {
                        String::new()
                    } else {
                        format!(" ({})", note.changed_files.join(", "))
                    },
                    note.selected,
                    note.failed
                );
            }
        }
        println!(
            "  (changes are measured since nitro last reacted to this tree, not against \
             git -- for a git diff view: nitro impact --base-ref HEAD)"
        );
    }
    // The test-gap signal prints in every state, including fallback: "this
    // change is invisible to the suite" matters MORE when the response is
    // running everything in the hope something sees it.
    for file in &report.changed_files_without_coverage {
        println!("  NO TEST COVERS {file} -- this change is invisible to the suite");
    }
    if let Some(reason) = &report.fallback_reason {
        println!("  would run everything: {reason}");
        return;
    }
    match &report.shards {
        Some(shard_plans) => {
            for (index, shard) in shard_plans.iter().enumerate() {
                println!(
                    "  SHARD {}/{} -- {} test(s), est {:.1}s",
                    index + 1,
                    shard_plans.len(),
                    shard.tests.len(),
                    shard.estimated_ms as f64 / 1000.0
                );
                for id in &shard.tests {
                    println!("    {id}");
                }
            }
        }
        None => {
            for id in &report.would_run {
                println!("  WOULD RUN {id}");
            }
        }
    }
    for id in &report.cached {
        println!("  CACHED    {id} (already known to pass on this exact content)");
    }
}
