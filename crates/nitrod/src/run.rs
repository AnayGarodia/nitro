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
//! The RESULT CACHE lives here too, and for the same reason. Deciding that a
//! selected test need not be executed -- because every file it depends on is
//! byte-identical to a state in which it has already been observed to pass -- is
//! a decision about WHAT RUNS, not about how it runs, so it belongs on this side
//! of the split alongside selection rather than in `crate::pool`. Putting it here
//! also gives it exactly one production call site (`plan`'s final arm) reached by
//! the daemon and the CI path alike, which is what makes the ordering guarantee
//! below checkable by reading one function instead of two.
//!
//! What is deliberately NOT here: anything about how test IDs actually get
//! run (spawning workers, timeouts, retrying/evicting a wedged process). Both
//! the daemon and the CI path now dispatch through `crate::pool`'s
//! `WorkerPool`, which itself may run a selection on a single `WarmWorker` or
//! spread it across several, depending on how large the selection is (see
//! `pool`'s module doc for the sizing rules). What differs between the two
//! callers is only the pool's lifecycle: the daemon keeps one pool per
//! project alive across requests under an async lock, while the CI path
//! spawns a pool, runs one batch, and shuts it down. Those lifecycle shapes
//! are different enough, for different enough reasons, that forcing them
//! through one shared function would just push the daemon's
//! async-lock/timeout/eviction concerns onto the one-shot path for no
//! benefit. Everything upstream (what changed, what that selects) and
//! downstream (how a `WorkerResponse` updates the graph) of that split IS
//! shared, via this module.

use nitro_core::diff::WorkingTreeScan;
use nitro_core::graph::{DependencyGraph, SelectionResult};
use nitro_core::protocol::{ClientResponse, RunSummary, WorkerResponse};
use std::collections::{HashMap, HashSet};
use std::path::Path;

/// The two error-message prefixes `server::handle_run_with_config` (the
/// daemon path) and `nitro-cli`'s one-shot `ci::run` each report when the
/// same underlying step fails -- git-facing change detection, and starting
/// the worker pool. Defined once here, alongside the rest of what those two
/// callers share (see this module's doc), so the wording can't silently
/// drift between the socket-facing `ClientResponse::Error` the daemon builds
/// and the `anyhow::Context` the one-shot path attaches.
pub const CHANGED_FILES_SCAN_ERROR: &str = "failed to compute changed files";
pub const WORKER_START_ERROR: &str = "failed to start worker";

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
    WorkingTree(WorkingTreeScan),
    /// `--base-ref <ref>`: git's own answer, already resolved to a file list.
    BaseRef(Vec<String>),
}

impl ChangeScan {
    /// `Some` only for the no-`--base-ref` path -- see the `WorkingTree`
    /// variant's doc for what a caller must do with it once a run completes.
    pub fn scanned_hashes(&self) -> Option<&HashMap<String, String>> {
        self.working_tree().map(|scan| &scan.hashes)
    }

    /// The whole scan, content hashes and block structure together. `None` on the
    /// `--base-ref` path, which asks git rather than reading the tree and so has
    /// neither.
    pub fn working_tree(&self) -> Option<&WorkingTreeScan> {
        match self {
            ChangeScan::WorkingTree(scan) => Some(scan),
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
        None => {
            // One stat cache per project for the life of this process (see
            // `diff::ScanCache`): the daemon scans the same tree on every
            // request, speculation arm, and no-op, and re-hashing unchanged
            // files was most of that cost. The CLI's one-shot path shares
            // this code and simply gets a cold cache -- identical behavior,
            // no speedup, no divergence.
            static SCAN_CACHES: std::sync::OnceLock<
                std::sync::Mutex<HashMap<std::path::PathBuf, nitro_core::diff::ScanCache>>,
            > = std::sync::OnceLock::new();
            let caches = SCAN_CACHES.get_or_init(Default::default);
            let mut caches = caches.lock().expect("scan cache lock poisoned");
            let cache = caches.entry(project_path.to_path_buf()).or_default();
            Ok(ChangeScan::WorkingTree(
                nitro_core::diff::scan_working_tree_cached(project_path, cache)?,
            ))
        }
        Some(base) => Ok(ChangeScan::BaseRef(nitro_core::diff::changed_files(
            project_path,
            Some(base),
        )?)),
    }
}

/// Turns a `ChangeScan` into the graph's selection for it. Pure/in-memory (no
/// I/O), so unlike `scan_changes` there is no reason to call this before
/// acquiring whatever lock guards `graph`.
///
/// The `--base-ref` path passes no region information at all, so it selects
/// exactly what it always did: every test covering a changed file. That is
/// deliberate and not an omission. Git's answer is a file list with no content
/// behind it, and this path is what the correctness-validation harness and CI
/// measure nitro against; narrowing it would change the baseline the rest of the
/// project is checked with.
pub fn select(scan: &ChangeScan, graph: &DependencyGraph) -> SelectionResult {
    match scan {
        ChangeScan::WorkingTree(current) => {
            let files = changed_files_in(scan, graph);
            // Built only for the files that actually changed -- the whole-file
            // hash comparison above is the cheap first pass, and hashing regions
            // for a file nothing touched would be work with no possible effect.
            let available: HashMap<String, HashSet<String>> = files
                .iter()
                .filter_map(|file| {
                    current
                        .blocks
                        .get(file)
                        .map(|blocks| (file.clone(), blocks.available_hashes()))
                })
                .collect();
            let mut selection = graph.impacted_tests_with_regions(&files, Some(&available));
            widen_changed_test_files_with_unknown_tests(&mut selection, &files, current, graph);
            selection
        }
        ChangeScan::BaseRef(_) => graph.impacted_tests(&changed_files_in(scan, graph)),
    }
}

/// The exact changed-file list `select` computes its selection from -- the
/// same hash comparison, the same inert-path filter -- factored out so the
/// daemon and CI paths can also hand it to the caller as the ANSWER to "why
/// were these tests selected" (`RunSummary::changed_files`). One
/// implementation, so the explanation can never drift from the selection it
/// explains.
pub fn changed_files_in(scan: &ChangeScan, graph: &DependencyGraph) -> Vec<String> {
    match scan {
        ChangeScan::WorkingTree(current) => drop_presumed_inert(
            nitro_core::diff::changed_files_since_hashes(graph.file_hashes(), &current.hashes),
        ),
        ChangeScan::BaseRef(files) => drop_presumed_inert(files.clone()),
    }
}

/// THE NEW-TEST HOLE, closed. Selection works by test ID, and a test the
/// graph has never seen has no ID to select: an agent APPENDING a test to an
/// existing test file got that file's known tests re-run while the brand-new
/// test -- very possibly the failing reproduction it just wrote -- silently
/// never executed, and the run reported green. Reproduced end to end before
/// this existed (task #139).
///
/// Detection is by name, which the block scan now carries: a changed test
/// file whose current content declares a `def test_*` that no known ID for
/// that file mentions contains a test the graph cannot name. The response is
/// to dispatch the bare FILE instead of that file's individual IDs -- pytest
/// collects the whole file, new tests included, and their coverage enters the
/// graph the normal way. Cost: the first run after adding a test re-runs that
/// one file's other tests too; correctness pays for itself here.
///
/// Uncertainty widens, never narrows: a changed test file whose block data is
/// missing entirely (unparseable, non-scannable) also gets the bare-file
/// treatment, because "can't check for new tests" must not mean "assume there
/// are none". Limitation, stated: detection keys on pytest's default
/// `test_*` naming; a repo overriding `python_functions` keeps the old
/// behavior for names outside that convention.
fn widen_changed_test_files_with_unknown_tests(
    selection: &mut SelectionResult,
    changed_files: &[String],
    current: &WorkingTreeScan,
    graph: &DependencyGraph,
) {
    let mut widened: Vec<String> = Vec::new();
    for file in changed_files {
        let Some(known) = graph.tests_covering(file) else {
            continue;
        };
        let own_prefix = format!("{file}::");
        let own_ids: Vec<&String> = known
            .iter()
            .filter(|id| id.starts_with(&own_prefix))
            .collect();
        if own_ids.is_empty() {
            // Not a test file (nothing collects from it), so nothing new can
            // hide in it.
            continue;
        }
        let has_unknown_test = match current.blocks.get(file) {
            None => true, // no block data on a changed test file: can't rule a new test out
            Some(blocks) => blocks.blocks.iter().any(|block| {
                let Some(name) = block.name.as_deref() else {
                    return false;
                };
                block.is_definition
                    && name.starts_with("test")
                    && !own_ids.iter().any(|id| {
                        id.split("::").any(|segment| {
                            segment == name
                                || segment.strip_suffix(']').is_some_and(|s| {
                                    s.split_once('[').is_some_and(|(base, _)| base == name)
                                })
                                || segment
                                    .split_once('[')
                                    .is_some_and(|(base, _)| base == name)
                        })
                    })
            }),
        };
        if has_unknown_test {
            selection.test_ids.retain(|id| !id.starts_with(&own_prefix));
            widened.push(file.clone());
        }
    }
    selection.test_ids.extend(widened);
    selection.test_ids.sort();
}

/// Strips presumed-inert paths (docs, license/changelog files, `.github/` --
/// see `nitro_core::diff::is_presumed_inert` for the full argument and the
/// honesty budget it spends) from a changed-file list before selection sees
/// it. Applied identically to both scan shapes and by every caller of
/// `select`, so the daemon path, the CI path, and `nitro impact` can never
/// disagree about what a doc edit means. `NITRO_INERT=off` restores the old
/// behavior -- every changed file, inert or not, faces the unknown-file
/// check -- for the rare suite that reads its own docs.
fn drop_presumed_inert(files: Vec<String>) -> Vec<String> {
    if matches!(
        std::env::var("NITRO_INERT").as_deref().map(str::trim),
        Ok("off")
    ) {
        return files;
    }
    files
        .into_iter()
        .filter(|file| !nitro_core::diff::is_presumed_inert(file))
        .collect()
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
    ///
    /// Carries no cached IDs, and cannot: this variant is produced by the arm
    /// that returns BEFORE the result cache is consulted at all.
    Fallback(String),
    /// Every selected test was already known to pass on exactly this content.
    /// There is no worker round trip at all -- not a shorter pytest run, no
    /// pytest run. See `all_cached` for the response and the graph write.
    AllCached(Vec<String>),
    /// Run exactly `to_run` (never empty -- an empty one is `AllCached`), and
    /// report `cached_ids` as passes that were not re-executed.
    Selective {
        to_run: Vec<String>,
        cached_ids: Vec<String>,
    },
}

/// Classifies a `SelectionResult` into what the caller should do, and -- for a
/// confidently-selected batch only -- splits it into the tests that must really
/// execute and the ones the graph already knows the answer for.
///
/// Shared so "empty selection with no fallback means nothing to run, not run
/// everything" and "a fallback reason means run everything, not just the
/// (possibly empty) `test_ids` list" are decided identically by every caller
/// -- see `nitro_core::graph::DependencyGraph::impacted_tests`'s own doc for
/// why those two are different outcomes, not the same one.
///
/// # The result cache, and the ordering that makes it safe
///
/// The `else` arm below is THE cache split, and the only non-test place in the
/// whole workspace that calls `DependencyGraph::has_cached_pass` -- both entry
/// points reach it through here. Every test it sees was
/// selected by normal, confident, coverage-based selection, because the fallback
/// arm returned several lines earlier -- so the graph knows the complete set of
/// files each of them depends on. A test whose whole dependency set is
/// byte-identical to a state in which it has already been observed to pass cannot
/// produce a different result by running again, so its execution is skipped and the
/// known pass is reported instead. That is faster than even a selective run,
/// because the fastest test is the one that doesn't run.
///
/// Three properties are load-bearing, in this order:
///
/// - NEVER ON THE FALLBACK PATH. A fallback means the graph could not establish
///   confident coverage for something that changed, and a cache built on that same
///   coverage data has nothing trustworthy to say about it -- a test whose known
///   dependencies are all unchanged may still be affected by the very file the graph
///   knows nothing about. Suppressing runs on the one path that exists because
///   confidence is absent would defeat the point of having it. Structural, not
///   merely observed: `RunPlan::Fallback` is returned from the first arm, so a
///   fallback-selected test can never reach the cache check at all.
/// - ONE CALL SITE. `has_cached_pass` is called here and in no other production
///   code, by the daemon and the CI path alike (both call `plan`). Pooling did not
///   change that: `crate::pool` receives an already-cache-filtered list of IDs and
///   has no access to the graph at all, so there is nowhere else a test could be
///   checked against the cache. A second call site is the shape in which this
///   feature would regress, so there must not be one.
/// - GATED ON `scanned_hashes`. A `--base-ref` run asks git's question and never
///   scans or records content hashes, so there is nothing to compare against and
///   every selected test runs for real -- exactly as before this feature existed.
///
/// Everything about WHICH tests are eligible lives in
/// `DependencyGraph::has_cached_pass`; the rules above are the ones that must live
/// here, at the call site.
pub fn plan(
    selection: SelectionResult,
    graph: &DependencyGraph,
    scanned_hashes: Option<&HashMap<String, String>>,
) -> RunPlan {
    if let Some(reason) = selection.fallback_reason {
        RunPlan::Fallback(reason)
    } else if let Some(broken) = graph.last_run_broken() {
        // The last real pytest invocation could not complete (typically a
        // collection failure -- a test file that no longer imports). Nothing
        // recorded since then can be trusted to say "safe to skip": a
        // 0-selected or all-cached answer here would report a green summary
        // on a tree where plain pytest aborts. Force a real discovery run;
        // while the tree is still broken it errors out in milliseconds, and
        // the first run after the fix rebuilds what the breakage hid.
        RunPlan::Fallback(format!(
            "last run could not complete ({broken}); running everything until a run completes"
        ))
    } else if selection.test_ids.is_empty() {
        if !graph.baseline_established() {
            // First contact with this project: nothing has ever actually run,
            // so "0 selected" would be an assertion with zero evidence behind
            // it. One discovery run establishes the baseline (and is the run
            // an agent would expect from a test tool it just pointed at a
            // repo anyway).
            return RunPlan::Fallback(
                "nitro has never completed a run in this project; running everything to establish a baseline"
                    .to_string(),
            );
        }
        RunPlan::NothingToRun
    } else {
        let mut to_run = selection.test_ids;
        let mut cached_ids = Vec::new();
        if let Some(current) = scanned_hashes {
            // Built once for the whole request rather than per test: it is derived
            // from the entire `file_to_tests` map each time.
            let index = graph.dependency_index();
            let (cached, rest): (Vec<String>, Vec<String>) = to_run
                .into_iter()
                .partition(|id| graph.has_cached_pass(id, &index, current));
            cached_ids = cached;
            to_run = rest;
        }
        if to_run.is_empty() {
            RunPlan::AllCached(cached_ids)
        } else {
            // Known-failing tests run FIRST. The first red result is the
            // signal an agent (or a human with `-x`) acts on, and the tests
            // most likely to be red are the ones that were red last time.
            // pytest executes explicitly-named ids in argument order, and the
            // pool's partitioner preserves input order within its chunks, so
            // this ordering survives dispatch. Stable sort, alphabetical
            // within each class, so runs stay deterministic.
            let failing: HashSet<String> = graph.known_failing().cloned().collect();
            to_run.sort_by_key(|id| (!failing.contains(id), id.clone()));
            RunPlan::Selective { to_run, cached_ids }
        }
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
        cached: 0,
        cached_test_ids: vec![],
        flaky_test_ids: vec![],
        verified_full_runs: None,
        selection_alarm: None,
        missing_targets: vec![],
        changed_files: vec![],
        speculative: false,
        executed_test_ids: vec![],
        ..Default::default()
    })
}

/// Builds the response for `RunPlan::AllCached`: every selected test was already
/// known to pass on exactly this content, so no worker is contacted at all.
///
/// The hashes are still recorded, on the same terms as `nothing_to_run` and with
/// the same skip-the-write-if-nothing-moved guard: reaching this means every
/// changed file was known to the graph and every test it selected has a confirmed
/// pass for the current contents, so nitro really has reacted to this tree. Leaving
/// them stale would re-report the same files as changed forever.
pub fn all_cached(
    project_path: &Path,
    graph: &mut DependencyGraph,
    scanned_hashes: Option<&HashMap<String, String>>,
    cached_ids: Vec<String>,
) -> ClientResponse {
    if let Some(current) = scanned_hashes {
        if graph.file_hashes() != current {
            graph.record_file_hashes(current.clone());
            let _ = crate::persist::save(project_path, graph);
        }
    }
    let cached = cached_ids.len();
    ClientResponse::RunResult(RunSummary {
        selected: cached,
        total: cached.max(graph.known_files().len()),
        passed: cached,
        failed: 0,
        failures: vec![],
        fallback_reason: None,
        cached,
        cached_test_ids: cached_ids,
        flaky_test_ids: vec![],
        verified_full_runs: None,
        selection_alarm: None,
        missing_targets: vec![],
        changed_files: vec![],
        speculative: false,
        executed_test_ids: vec![],
        ..Default::default()
    })
}

/// Trust-ledger scoring for a completed `nitro run --all`, shared by the
/// daemon and the one-shot CI path (same single-implementation rule as
/// everything else in this module).
///
/// A full-suite run whose failures were all already known is direct evidence
/// that selective runs have not been hiding a failure: it increments the
/// graph's `verified_full_runs` counter and reports the new total. A NEW
/// failure blocks the increment; and if plain selection would not even have
/// SELECTED that test (`would_have_run` is the plain selection's impact set,
/// `None` when it fell back to everything), that is the one signature meaning
/// selection itself missed a dependency, and it is named in
/// `selection_alarm` rather than left to look like an ordinary red test.
pub fn score_full_run(
    project_path: &Path,
    graph: &mut DependencyGraph,
    mut response: ClientResponse,
    would_have_run: Option<&std::collections::HashSet<String>>,
) -> ClientResponse {
    if let ClientResponse::RunResult(summary) = &mut response {
        // Keyed off DAEMON knowledge (`known_failing_before`), not the
        // client-facing `previously_failing` label: the ledger asks whether
        // the full suite agreed with what selection already knew, and a
        // failure a background pre-run discovered (but no client was shown
        // yet) was known -- selection was already re-running it. The
        // client-facing label deliberately calls that same failure NEW.
        let new_failures: Vec<&str> = summary
            .failures
            .iter()
            .filter(|f| !f.known_failing_before)
            .map(|f| f.id.as_str())
            .collect();
        if new_failures.is_empty() {
            summary.verified_full_runs = Some(graph.record_verified_full_run());
            let _ = crate::persist::save(project_path, graph);
        } else {
            summary.verified_full_runs = Some(graph.verified_full_runs());
            if let Some(would) = would_have_run {
                let missed: Vec<&str> = new_failures
                    .iter()
                    .copied()
                    .filter(|id| !would.contains(*id))
                    .collect();
                if !missed.is_empty() {
                    summary.selection_alarm = Some(format!(
                        "{} new failure(s) that a plain `nitro run` would NOT have \
                         selected: {}. This means nitro's selection missed a real \
                         dependency -- please report it, and rely on `nitro run --all` \
                         until it is fixed.",
                        missed.len(),
                        missed.join(", ")
                    ));
                }
            }
        }
    }
    response
}

/// Wipes the cached passes of every test that was dispatched to a run whose
/// outcomes never came back -- a transport failure or a timeout -- and persists
/// that immediately.
///
/// This exists because of the pooled dispatch shape specifically. A pooled run
/// writes a command to every worker and then reads the replies in turn, so worker
/// 1 can hand back a `WorkerResponse` containing a real, observed FAILURE and
/// worker 2 can then die or hang, at which point `WorkerPool::run_tests` returns
/// `Err` and those already-collected responses are discarded with it. The failure
/// really was observed, but it never reaches `apply_run_result`'s invalidation
/// loop, so without this the test's stale passing fingerprint would survive -- and
/// since the hashes deliberately stay stale on an errored run, the next plain run
/// would re-select that test and serve it a cached PASS on content it was just
/// watched fail. That is the exact bug the unconditional invalidation in
/// `apply_run_result` was written to close, reachable again through a seam that
/// did not exist when it was written. A single warm worker could not produce it:
/// a worker that dies or wedges delivers no results at all, so there is no
/// observation to lose.
///
/// Deliberately uniform rather than "only when a partition really was lost": after
/// a transport failure or a timeout the outcome of every dispatched test is
/// unknown, and unknown resolves toward running. It is therefore stricter than
/// strictly necessary on the single-worker path, where nothing could have been
/// observed -- over-invalidation, in the safe direction, costing one real run of a
/// test that might not have needed one.
///
/// Applies to a fallback run too, not only a `Selective` one. A fallback passes no
/// explicit IDs to `crate::pool::WorkerPool::run_tests`, but the pool now derives
/// them itself from a live pytest collection and partitions them, so a fallback has
/// siblings whose observed results can be lost in exactly the same way. That is why
/// the caller reads the dispatched list off `WorkerPool::dispatched` rather than
/// from the request: the request no longer knows.
///
/// An empty `dispatched` means nothing was handed to a worker whose outcome could
/// have been observed and lost -- a sequential fallback (which names no IDs and,
/// being one process, delivers either all its results or none), or a failure before
/// any dispatch at all. There is nothing to wipe, so there is nothing to persist
/// either.
///
/// Records NO file hashes, deliberately: this is an errored run, the hashes stay
/// stale, and the next run therefore re-selects exactly these tests. That is what
/// makes wiping their fingerprints sufficient rather than merely tidy.
pub fn invalidate_dispatched(
    project_path: &Path,
    graph: &mut DependencyGraph,
    dispatched: &[String],
) {
    if dispatched.is_empty() {
        return;
    }
    for test_id in dispatched {
        // `_matching`, not the exact-key wipe: a targeted run dispatches the
        // agent's own strings, which may be file or directory PATHS. The
        // exact-key wipe silently no-ops on those, leaving cached passes for
        // tests a lost run may have just observed failing (review finding).
        graph.record_non_pass_matching(test_id);
    }
    let _ = crate::persist::save(project_path, graph);
}

/// Folds a completed `WorkerResponse` into the graph and produces the final
/// `ClientResponse` -- stale-test pruning, coverage recording, hash recording,
/// and the summary counts. Shared by both the daemon path and the one-shot CI
/// path so a project's `.nitro/graph.json` ends up in the exact same shape
/// and gets exactly the same self-healing behavior (see the stale-ID pruning
/// below) no matter which one produced it.
///
/// Answers, for every failure in `worker_response`, the first question an agent
/// asks a red test run: "did I just break this, or was it broken when I got
/// here?" -- writing the answer onto the results themselves
/// (`TestResult::previously_failing` / `TestResult::suspect_changes`, see their
/// field docs for the exact meaning of each).
///
/// A test already in the graph's standing-failure set gets `previously_failing`
/// and nothing more: its failure predates this edit, and naming this edit's
/// changes as suspects would be exactly the misdirection the flag exists to
/// prevent. A NEW failure gets suspects derived from three things this run
/// actually observed: the files that changed since the last run (old hashes vs.
/// this scan), the lines the failing test executed THIS run (its coverage), and
/// the dependency regions recorded for it BEFORE this run. A definition block
/// the test ran through whose hash the old record has never seen is an edited
/// or new function on the test's own execution path -- as close to "your change
/// did this" as static evidence gets.
///
/// Best-effort by design: a `--base-ref` run has no scan, a first-ever failure
/// has no old record, a non-Python file has no blocks. Every such gap degrades
/// to a coarser suspect (whole file) or to silence, never to a wrong name.
/// Nothing here feeds selection, caching, or the graph -- it annotates the
/// report and stops.
/// Collapse failures that are the SAME failure into one full report plus
/// references. Motivated by a real payload: click's 61 environment-broken
/// pager tests each carried an identical traceback, and 61 copies of one
/// traceback is the single largest waste of agent context nitro produces.
///
/// Two failures cluster when the TAIL of their failure detail -- the last
/// three non-empty lines, whitespace-normalized -- matches exactly. The tail
/// is where the exception type, message, and failing assertion live; heads
/// differ per test (parametrized ids, per-test stack frames) even when the
/// failure is one bug. The FIRST failure of each cluster keeps its full
/// detail; every later member drops the duplicate detail and carries
/// `same_failure_as` naming the representative instead. Verdicts are
/// untouched -- every member still counts failed, is still named, still
/// enters the failing set; only the redundant BYTES go.
fn cluster_identical_failures(worker_response: &mut WorkerResponse) {
    fn tail_key(detail: &str) -> Option<String> {
        let lines: Vec<&str> = detail
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect();
        if lines.is_empty() {
            return None;
        }
        let start = lines.len().saturating_sub(3);
        Some(lines[start..].join("\n"))
    }
    let mut representative_by_tail: HashMap<String, String> = HashMap::new();
    for result in &mut worker_response.results {
        if result.passed || !result.executed {
            continue;
        }
        let Some(detail) = &result.failure_detail else {
            continue;
        };
        let Some(key) = tail_key(detail) else {
            continue;
        };
        match representative_by_tail.get(&key) {
            None => {
                representative_by_tail.insert(key, result.id.clone());
            }
            Some(representative) => {
                result.same_failure_as = Some(representative.clone());
                result.failure_detail = None;
            }
        }
    }
}

fn attribute_failures(
    graph: &DependencyGraph,
    worker_response: &mut WorkerResponse,
    scan: Option<&WorkingTreeScan>,
) {
    // Two "already failing" questions, answered separately (see the two
    // fields' docs in protocol.rs). The daemon-knowledge set feeds the trust
    // ledger; the client-facing "(already failing before this change)" label
    // keys off what the client was actually SHOWN -- background pre-runs
    // record verdicts before any client sees them, and labeling a
    // just-introduced regression "already failing" because a speculation got
    // there first told a real evaluation agent to disregard its own bug.
    let previously_known: HashSet<&String> = graph.known_failing().collect();
    let changed_files: HashSet<String> = scan
        .map(|s| {
            nitro_core::diff::changed_files_since_hashes(graph.file_hashes(), &s.hashes)
                .into_iter()
                .collect()
        })
        .unwrap_or_default();
    // For the revert-would-fix proof below: the graph's dependency index and
    // its file hashes are, at this point in the run (before any mutation),
    // exactly the PRE-EDIT state -- so `has_cached_pass` against them asks
    // "is this test known to pass on the content every dependency had before
    // this change?". Built once; the per-test call is a hash-map lookup plus
    // one fingerprint.
    let pre_edit_index = graph.dependency_index();
    for result in &mut worker_response.results {
        if result.passed || !result.executed {
            continue;
        }
        result.known_failing_before = previously_known.contains(&result.id);
        if graph.reported_failing_contains(&result.id) {
            result.previously_failing = true;
            continue;
        }
        // The strongest claim first: a NEW failure whose pass cache holds a
        // fingerprint for exactly the pre-edit content of all its
        // dependencies is provably fixed by reverting this run's changes.
        // Independent of the suspect heuristics below -- this is evidence,
        // not inference -- and false only ever means "no proof available".
        //
        // The cached pass is the same evidence either way; what it MEANS
        // depends on whether a change happened at all. When this run scanned
        // the tree and found nothing changed, "reverting this change fixes
        // it" names a change that does not exist -- the test is failing on
        // content it has already passed on, which is the signature of
        // test-order dependence, not of an edit. A blind evaluation was told
        // exactly that on click's pager subset (zero changes, 61 failures,
        // "reverting this change provably fixes it"), and a false causal
        // claim costs more trust than a missing one. A run with no scan
        // (`--base-ref`) knows its changed files through git instead, so
        // absence of a scan is not evidence of an unchanged tree and the
        // ordinary claim still stands there.
        let cached_pass = graph.has_cached_pass(&result.id, &pre_edit_index, graph.file_hashes());
        let nothing_changed = scan.is_some() && changed_files.is_empty();
        result.reverting_would_fix = cached_pass && !nothing_changed;
        result.passed_on_this_content = cached_pass && nothing_changed;
        let Some(scan) = scan else {
            continue;
        };
        let Some(covered) = worker_response.coverage.get(&result.id) else {
            continue;
        };
        let mut suspects: Vec<String> = Vec::new();
        for (file, lines) in covered {
            if !changed_files.contains(file) {
                continue;
            }
            match (
                scan.blocks.get(file),
                graph.recorded_regions(file, &result.id),
            ) {
                (Some(blocks), Some(old)) => {
                    let names = blocks.changed_definitions(lines, old);
                    if !names.is_empty() {
                        suspects.extend(names.into_iter().map(|n| format!("{file}::{n}")));
                    } else if blocks.preamble_changed(old) {
                        suspects.push(format!("{file} (module-level code)"));
                    } else {
                        // The file changed and the test covers it, but every
                        // block the test ran is one its record already knew.
                        // Say so at file granularity rather than guessing a
                        // function.
                        suspects.push(file.clone());
                    }
                }
                _ => suspects.push(file.clone()),
            }
        }
        suspects.sort();
        suspects.dedup();
        result.suspect_changes = suspects;
    }
}

/// `scanned_hashes` and `fallback_reason` are threaded through from the
/// `ChangeScan`/`SelectionResult` this run was computed from -- see their
/// respective doc comments for why each is needed here specifically (hash
/// recording must happen only after a run actually completes; the fallback
/// reason must reach the final summary even though it played no further part
/// in running the tests themselves). `cached_ids` comes from `plan`'s cache split
/// (`RunPlan::Selective`), and is empty on every path that never reached it.
///
/// This function also owns BOTH halves of the result cache's update, and the
/// order they appear in below is the whole of what makes the cache safe. See the
/// comments on each.
/// `advance_baseline: false` is the safety hinge of targeted runs (`nitro run
/// <targets>` / `-k EXPR`): such a run executes only the AGENT'S chosen subset,
/// not the diff's full impact set, so completing one proves nothing about the
/// other impacted tests. Advancing the file-hash baseline anyway would make the
/// next plain `nitro run` see those files as "unchanged" and permanently skip
/// the tests the targeted run left unrun -- silent under-selection, the one
/// failure this project treats as a bug rather than a tradeoff. So a targeted
/// run records everything that can only help (verdicts, coverage, cached
/// passes -- the pass cache then serves those same tests instantly on the next
/// plain run) but leaves the baseline and the run-completed markers untouched.
pub fn apply_run_result(
    project_path: &Path,
    graph: &mut DependencyGraph,
    mut worker_response: WorkerResponse,
    scan: Option<&WorkingTreeScan>,
    fallback_reason: Option<String>,
    cached_ids: Vec<String>,
    advance_baseline: bool,
) -> ClientResponse {
    // The result cache still fingerprints over WHOLE-FILE content hashes and
    // nothing else -- deliberately left exactly as reviewed. See this module's
    // note above `record_pass`'s call below.
    let scanned_hashes = scan.map(|s| &s.hashes);
    // FAILURE ATTRIBUTION, computed before anything below mutates the graph.
    // Both of its inputs describe the state of the world BEFORE this run --
    // which tests were already failing, and what each test's dependencies
    // looked like when they were last recorded -- and both are overwritten
    // further down this function (`record_verdict` moves the failing set,
    // `record_covered_regions` replaces the region records, `record_file_hashes`
    // moves the changed-files baseline). Read them first or read them wrong.
    attribute_failures(graph, &mut worker_response, scan);
    cluster_identical_failures(&mut worker_response);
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

    // CACHE INVALIDATION. Deliberately unconditional, and deliberately placed here --
    // before the error return below and outside any `scanned_hashes` guard.
    //
    // Every result in hand is a real, completed observation of a test. Any observation
    // that is not an executed pass -- a failure, or a test that was only collected and
    // skipped -- means nitro can no longer claim to know that this test passes on ANY
    // content, so its whole cache goes. Getting the placement wrong here is the one way
    // this feature can produce the failure the project exists to prevent: reporting a
    // pass for a test that was just watched fail.
    //
    // Not gated on `scanned_hashes`, because invalidation does not need it. Only
    // `record_pass` (below) needs content hashes to build a fingerprint; wiping needs
    // only a test ID. Gating both on the same condition meant a `--base-ref` run -- which
    // never scans content hashes -- observed a failure and left every stale passing
    // fingerprint intact, so the next plain run served a cached PASS for a test that had
    // failed one run earlier on byte-identical content. Reproduced end to end; see
    // `a_failure_observed_on_a_base_ref_run_invalidates_the_cache_for_later_plain_runs`.
    //
    // Above the error return, because the worker can report a pytest-level error
    // ALONGSIDE results for tests that did produce verdicts before it gave up (see
    // nitro_worker's `_run_tests`). Those failures are just as real as any other, and
    // returning before wiping them would preserve stale passing fingerprints for tests
    // observed failing.
    //
    // Pooling changes nothing here: `pool::merge_responses` concatenates every
    // partition's results into the one `worker_response` this loop walks, so a failure
    // seen by any worker in the pool invalidates exactly as it would have from a single
    // sequential worker.
    for result in &worker_response.results {
        if !(result.passed && result.executed) {
            graph.record_non_pass(&result.id);
        }
        // Verdicts feed the standing-failure set: a failed test joins every
        // future selection until it passes for real; a skip carries no
        // verdict either way (executed=false, passed=true reads as skipped).
        if result.executed {
            graph.record_verdict(&result.id, result.passed);
            // Scheduling metadata only (see the graph field's doc): recorded
            // unconditionally -- targeted runs and failures included -- because
            // a duration can only ever influence how a future batch is
            // BALANCED across workers, never what is selected, so there is no
            // baseline-advancement hazard in keeping it fresh.
            graph.record_duration(&result.id, result.duration_ms);
        }
    }

    if let Some(err) = worker_response.error {
        // Remember that this tree could not complete a run: until a later
        // invocation completes cleanly, `plan` refuses to answer "nothing to
        // run" from the graph alone (see `DependencyGraph::last_run_broken`).
        graph.record_run_broken(&err);
        // This arm is the only one that returns between the invalidation above and the
        // save at the end of a completed run, so it has to persist that invalidation
        // itself. A wipe held only in memory would be undone by the next daemon restart
        // reloading the stale fingerprints from `.nitro/graph.json` -- which is the same
        // bug again, just deferred. Nothing else about the graph is saved here: the
        // hashes deliberately stay stale on an errored run.
        let _ = crate::persist::save(project_path, graph);

        // The worker process itself is healthy and answered normally -- this
        // is pytest reporting it could not complete a collect-and-run pass at
        // all, not a transport failure. Report it as an error rather than
        // falling through to a RunResult -- otherwise an empty `results`
        // would be indistinguishable from "nothing needed to run."
        return ClientResponse::Error {
            message: format!("worker run failed: {err}"),
        };
    }

    // Coverage recording, now in two halves. `record_coverage` keeps doing exactly
    // what it did -- which files a test touches, feeding `known_files` and the
    // unknown-file fallback. `record_covered_regions` adds the finer question of
    // WHICH PARTS of each of those files the test depends on.
    //
    // The regions are resolved against the PRE-RUN scan's block structure, never
    // against a fresh read of the file: the worker's line numbers describe the
    // content the test executed, and that is the content the scan captured. Re-
    // reading here would attribute those line numbers to whatever the agent has
    // typed since, which is how a test could end up recorded as depending on a
    // region it never ran.
    //
    // Every gap resolves to `None`, which erases rather than keeps any previous
    // record (see `record_covered_regions`): a `--base-ref` run with no scan, a
    // file outside the scanned tree, a non-Python or unparseable file, a line
    // number that lands outside every block.
    let block_layout = scan.map(|s| &s.blocks);

    // Import-time regions first, and for every file the worker measured -- not just
    // files some test covers. Recorded per FILE, because import-time code runs
    // before any test's context is open and so belongs to every test covering that
    // file equally.
    //
    // ONLY files this run actually measured. Iterating the whole scan and erasing
    // every file the run did not import was a real under-selection bug: a selective
    // run imports only what its own tests need, so it "reported nothing" for most
    // of the tree, and wiping those records destroyed the only evidence that any of
    // those files run code at import. One ordinary selective run was enough to
    // bring the whole import-time hole back.
    //
    // A file this run did not import tells us NOTHING NEW about its import-time
    // behavior, so its record is left exactly as it was. That is the opposite of
    // the rule for per-test coverage (`record_covered_regions` below), and the
    // difference is the point: erasing a per-test record forces that test to be
    // re-verified, which is the safe direction, while erasing the import record
    // removes the only thing that would have forced anything.
    // NOT on a targeted run (`advance_baseline == false`), and this gate is
    // load-bearing: the import record is per FILE and speaks for EVERY test
    // covering it, but a targeted run re-imported the file on behalf of only
    // its own subset. Refreshing the shared record to the new content would
    // make a module-level edit read as "unchanged" for all the OTHER tests
    // covering the file -- they'd never run on the new content at all. Found
    // by this feature's own cache test: the file-hash baseline was correctly
    // held back while this record advanced underneath it. Leaving the record
    // stale instead means the next plain run over-selects every test covering
    // the file (the ones the targeted run already passed are served from the
    // pass cache), which is the direction that costs speed, never safety.
    if advance_baseline {
        if let Some(layout) = block_layout {
            for (file, lines) in &worker_response.import_coverage {
                graph.record_import_regions(
                    file,
                    layout.get(file).and_then(|b| b.import_regions(lines)),
                );
                // The preamble is the other half of the same measurement: for
                // an import-ONLY file (no per-test coverage anywhere), the
                // regions deliberately exclude module-level statements --
                // those live in the preamble -- so the unknown-file gate in
                // `impacted_tests_with_regions` needs this hash to prove a
                // change is import-invisible. See `file_import_preambles`.
                if let Some(blocks) = layout.get(file) {
                    graph.record_import_preamble(file, blocks.preamble_hash.clone());
                }
            }
        }
    }

    for result in &worker_response.results {
        if let Some(covered) = worker_response.coverage.get(&result.id) {
            let files: Vec<String> = covered.keys().cloned().collect();
            graph.record_coverage(&result.id, &files);
            for (file, lines) in covered {
                let regions = block_layout
                    .and_then(|layout| layout.get(file))
                    .and_then(|blocks| blocks.dependency_for(lines));
                graph.record_covered_regions(&result.id, file, regions);
            }
        }
    }

    // The constructive half of the cache update -- the half that can only ever make a
    // future run FASTER, never safer. Unlike the invalidation above it is conditional,
    // on two things:
    //
    // - `scanned_hashes`: a fingerprint is meaningless without the content hashes it is
    //   computed over, and a `--base-ref` run never scans them. Such a run simply
    //   records no passes. That direction is free: fewer cache entries means more real
    //   runs.
    // - reaching this point at all, i.e. after the error return, so a pass reported by a
    //   run that pytest could not complete is never cached.
    //
    // Placed AFTER the coverage loop above, so a test that just gained a dependency is
    // fingerprinted against its real, current dependency set rather than a stale smaller
    // one that would then read as "unchanged" while the new file changed.
    //
    // Recorded regardless of how the test got selected -- including on a fallback run,
    // which is where a test's first-ever pass is recorded in practice. Only the SKIP
    // side of the cache is gated on confident selection (see `plan`); gating the
    // recording side too would leave the cache permanently empty for exactly the tests
    // it should serve.
    //
    // NOT converted to region granularity, deliberately. The cache answers a
    // different question from selection -- "has this exact tree state already been
    // observed to pass this test" -- and a whole-file fingerprint is the strictest
    // possible way to ask it, so region fidelity could only ever make the cache
    // MORE willing to suppress a run. There is also almost nothing to win: a test
    // whose regions are all intact is no longer selected at all, so it never
    // reaches the cache. Widening the most safety-sensitive mechanism in the
    // project for that is not a trade worth making, and leaving it untouched keeps
    // its two rounds of review valid.
    if let Some(current) = scanned_hashes {
        let index = graph.dependency_index();
        for result in &worker_response.results {
            // `!flaky`: a pass produced only by the quarantine retry is real
            // for THIS run's summary, but caching it would let a test known
            // to flake on this exact content be reported as passing without
            // ever running again.
            if result.passed && result.executed && !result.flaky {
                graph.record_pass(&result.id, &index, current);
            }
        }
    }

    if advance_baseline {
        graph.record_run_completed();
        // The run completed: pytest collected and ran, and every result is in
        // hand. Only now is it true that nitro has reacted to these file
        // contents, so only now may their hashes be recorded as the baseline the
        // NEXT run measures against -- see `ChangeScan::WorkingTree`'s doc.
        if let Some(current) = scanned_hashes {
            graph.record_file_hashes(current.clone());
        }
    }
    let _ = crate::persist::save(project_path, graph);

    let executed_passed = worker_response.results.iter().filter(|r| r.passed).count();
    let failed = worker_response.results.len() - executed_passed;
    let failures = worker_response
        .results
        .iter()
        .filter(|r| !r.passed)
        .cloned()
        .collect();
    let mut flaky_test_ids: Vec<String> = worker_response
        .results
        .iter()
        .filter(|r| r.flaky)
        .map(|r| r.id.clone())
        .collect();
    flaky_test_ids.sort();

    // Cache-skipped tests count as selected and as passed: they were selected, and
    // they are known to pass on this exact content. `cached` is what keeps that
    // distinguishable from a fresh execution rather than silently identical to one.
    let cached = cached_ids.len();
    let selected = worker_response.results.len() + cached;

    // For the speculation store only (see the field's doc in protocol.rs):
    // which IDs this run REALLY executed, verdict and all. Skips and
    // collect-only results stay out -- a targeted claim served for a test
    // that was merely collected would report a verdict nobody produced.
    let executed_test_ids: Vec<String> = worker_response
        .results
        .iter()
        .filter(|r| r.executed)
        .map(|r| r.id.clone())
        .collect();

    ClientResponse::RunResult(RunSummary {
        selected,
        total: selected.max(graph.known_files().len()),
        passed: executed_passed + cached,
        failed,
        failures,
        fallback_reason,
        cached,
        cached_test_ids: cached_ids,
        flaky_test_ids,
        verified_full_runs: None,
        selection_alarm: None,
        missing_targets: vec![],
        changed_files: vec![],
        speculative: false,
        executed_test_ids,
        ..Default::default()
    })
}

/// The client boundary's bookkeeping, applied to every `RunResult` that
/// actually reaches a client (and ONLY those -- speculative pre-runs and
/// idle verifications never come through here). This is the second half of
/// the false-green fix; see `DependencyGraph::reported_failing` for the
/// state it maintains and the two trust bugs it exists for.
///
/// Three things happen, in order:
/// 1. `background_resolved` is computed: previously-reported failures that
///    now pass without appearing in this response's own results. The blind
///    eval's confirmed false green was exactly this set going unannounced --
///    61 failures shown once, cleared by a background full run, and the next
///    bare `nitro run` answering "0 selected, 0 failed" as if they had never
///    existed.
/// 2. `reported_failing` updates from this response's own contents (never a
///    wholesale sync -- see `reconcile_reported_failures`).
/// 3. A plain response that selected nothing picks up the pending
///    background-run note (a bare run measures change since nitro LAST
///    REACTED, and a background run reacts -- without the note, "0 selected"
///    after a real edit reads as the edit being ignored), and the note is
///    consumed either way.
///
/// The caller owns persistence: this mutates the graph, and a
/// `reported_failing` update that lives only in memory would be forgotten by
/// a daemon restart and re-mislabel everything it tracked.
pub fn finalize_client_summary(
    graph: &mut DependencyGraph,
    summary: &mut nitro_core::protocol::RunSummary,
) {
    let mut shown: HashMap<String, bool> = HashMap::new();
    for id in &summary.executed_test_ids {
        shown.insert(id.clone(), true);
    }
    for id in &summary.cached_test_ids {
        shown.insert(id.clone(), true);
    }
    // Failures last, overriding the executed-passes default above.
    for failure in &summary.failures {
        shown.insert(failure.id.clone(), false);
    }
    summary.background_resolved = graph.reconcile_reported_failures(&shown);
    if summary.selected == 0 {
        summary.background_note = graph.last_background_run().cloned();
    }
    graph.clear_background_run();
}

#[cfg(test)]
mod tests {
    use super::*;
    use nitro_core::pyblocks;

    const SOURCE: &str = "def alpha(n):\n    return n + 1\n";

    fn graph_with_regions() -> DependencyGraph {
        let blocks = pyblocks::analyze(SOURCE.as_bytes()).unwrap();
        let mut graph = DependencyGraph::new();
        graph.record_coverage("test_alpha", &["lib.py".to_string()]);
        graph.record_covered_regions("test_alpha", "lib.py", blocks.dependency_for(&[2]));
        graph
    }

    /// The `--base-ref` path must be exactly what it was. It is a separate
    /// question (git's notion of change, against a named ref) answered by a
    /// separate code path, and it is what the correctness-validation harness and
    /// CI measure nitro with -- so it gets git's file list, no region data, and
    /// therefore every test covering a changed file, region records or not.
    #[test]
    fn a_base_ref_run_ignores_region_records_entirely() {
        let graph = graph_with_regions();
        let scan = ChangeScan::BaseRef(vec!["lib.py".to_string()]);

        let selection = select(&scan, &graph);
        assert_eq!(selection.test_ids, vec!["test_alpha".to_string()]);
        assert_eq!(
            selection.test_ids,
            graph.impacted_tests(&["lib.py".to_string()]).test_ids,
            "the base-ref path must produce literally what the pre-region function does"
        );
        assert!(scan.working_tree().is_none());
        assert!(scan.scanned_hashes().is_none());
    }

    /// A working-tree scan with no block data for the changed file -- the
    /// non-Python and unparseable cases -- must also behave exactly as before.
    #[test]
    fn a_working_tree_scan_with_no_block_data_selects_every_covering_test() {
        let graph = graph_with_regions();
        let mut scan = WorkingTreeScan::default();
        scan.hashes
            .insert("lib.py".to_string(), "changed".to_string());

        let selection = select(&ChangeScan::WorkingTree(scan), &graph);
        assert_eq!(selection.test_ids, vec!["test_alpha".to_string()]);
        assert_eq!(selection.fallback_reason, None);
    }
}

#[cfg(test)]
mod broken_run_gate {
    use super::*;
    use nitro_core::graph::DependencyGraph;

    /// A tree whose last pytest invocation could not complete (a collection
    /// error: a test file that no longer imports) must not be answered from
    /// the graph alone. Every plan shape that would SKIP invoking pytest --
    /// nothing-to-run, all-cached -- resolves to a forced fallback while the
    /// marker is set, and the marker clears only on a completed run. Found
    /// by the OSS soak: a missing test dependency made plain pytest abort on
    /// every commit while nitro's 0-selected runs reported "0 failed".
    #[test]
    fn a_broken_last_run_forces_a_real_invocation_until_one_completes() {
        let mut graph = DependencyGraph::new();
        graph.record_coverage("test_a", &["foo.py".to_string()]);
        graph.record_run_broken("pytest exited with code 2");

        let empty = graph.impacted_tests(&[]);
        match plan(empty, &graph, None) {
            RunPlan::Fallback(reason) => {
                assert!(
                    reason.contains("could not complete"),
                    "the forced fallback must say why: {reason}"
                );
            }
            _ => panic!("a 0-selected plan on a broken tree must force a real run"),
        }

        graph.record_run_completed();
        match plan(graph.impacted_tests(&[]), &graph, None) {
            RunPlan::NothingToRun => {}
            other => panic!(
                "after a completed run the marker must clear: {:?}",
                std::mem::discriminant(&other)
            ),
        }
    }
}

#[cfg(test)]
mod first_run_baseline {
    use super::*;
    use nitro_core::graph::DependencyGraph;

    /// A graph that has never completed a run may not answer "nothing to
    /// run", however empty the diff -- the claim has no evidence behind it
    /// (OSS soak: fresh clone at a merge commit + env-broken suite =
    /// silent green). One completed run establishes the baseline and
    /// restores the ordinary nothing-to-run answer.
    #[test]
    fn an_empty_selection_before_any_completed_run_forces_a_baseline_run() {
        let mut graph = DependencyGraph::new();
        match plan(graph.impacted_tests(&[]), &graph, None) {
            RunPlan::Fallback(reason) => assert!(reason.contains("baseline"), "{reason}"),
            _ => panic!("an untested project must run everything once, not report 0 selected"),
        }
        graph.record_run_completed();
        assert!(matches!(
            plan(graph.impacted_tests(&[]), &graph, None),
            RunPlan::NothingToRun
        ));
    }

    /// The boltons finding, pinned: a commit that touches only a doc file
    /// must not stampede the whole suite through the unknown-file fallback,
    /// while an unknown file that could actually feed a test still must.
    #[test]
    fn a_doc_only_change_selects_nothing_instead_of_falling_back() {
        let mut graph = DependencyGraph::new();
        graph.record_coverage("test_a.py::t", &["a.py".to_string()]);
        graph.record_file_hashes(HashMap::from([("a.py".to_string(), "h1".to_string())]));

        // CHANGELOG.md appears with no recorded hash -- exactly how a fresh
        // doc edit looks -- and would have read as an unknown changed file.
        let scan = ChangeScan::WorkingTree(WorkingTreeScan {
            hashes: HashMap::from([
                ("a.py".to_string(), "h1".to_string()),
                ("CHANGELOG.md".to_string(), "dochash".to_string()),
            ]),
            blocks: HashMap::new(),
        });
        let selection = select(&scan, &graph);
        assert_eq!(selection.fallback_reason, None, "{selection:?}");
        assert!(selection.test_ids.is_empty(), "{selection:?}");

        // Control: a non-inert unknown file (a fixture) keeps the fallback.
        let scan = ChangeScan::WorkingTree(WorkingTreeScan {
            hashes: HashMap::from([
                ("a.py".to_string(), "h1".to_string()),
                ("tests/data.json".to_string(), "fixturehash".to_string()),
            ]),
            blocks: HashMap::new(),
        });
        let selection = select(&scan, &graph);
        assert!(
            selection.fallback_reason.is_some(),
            "an unknown fixture-shaped file must still run everything: {selection:?}"
        );
    }

    /// Failing-first ordering: the first result an agent reads should be the
    /// one most likely to matter, and that is the test that was red last run.
    #[test]
    fn known_failing_tests_are_ordered_first_in_a_selective_plan() {
        let mut graph = DependencyGraph::new();
        for test in ["test_a.py::t1", "test_b.py::t2", "test_c.py::t3"] {
            graph.record_coverage(test, &["shared.py".to_string()]);
        }
        graph.record_verdict("test_c.py::t3", false);
        let selection = SelectionResult {
            test_ids: vec![
                "test_a.py::t1".to_string(),
                "test_b.py::t2".to_string(),
                "test_c.py::t3".to_string(),
            ],
            fallback_reason: None,
        };
        match plan(selection, &graph, None) {
            RunPlan::Selective { to_run, .. } => assert_eq!(
                to_run,
                vec![
                    "test_c.py::t3".to_string(),
                    "test_a.py::t1".to_string(),
                    "test_b.py::t2".to_string(),
                ]
            ),
            other => panic!("expected Selective, got {}", plan_name(&other)),
        }
    }

    fn plan_name(plan: &RunPlan) -> &'static str {
        match plan {
            RunPlan::NothingToRun => "NothingToRun",
            RunPlan::Fallback(_) => "Fallback",
            RunPlan::AllCached(_) => "AllCached",
            RunPlan::Selective { .. } => "Selective",
        }
    }
}

#[cfg(test)]
mod score_full_run_tests {
    use super::*;
    use nitro_core::protocol::TestResult;

    fn failure(id: &str, already_failing: bool) -> TestResult {
        TestResult {
            id: id.to_string(),
            passed: false,
            duration_ms: 1,
            failure_detail: None,
            flaky: false,
            previously_failing: already_failing,
            known_failing_before: already_failing,
            suspect_changes: vec![],
            reverting_would_fix: false,
            passed_on_this_content: false,
            same_failure_as: None,
            executed: true,
        }
    }

    /// Clustering rules pinned: identical traceback tails collapse onto the
    /// first occurrence (full detail kept there, members carry the
    /// reference and drop theirs); different tails never cluster; passes and
    /// detail-less failures are untouched; verdict counts are untouched.
    #[test]
    fn identical_failure_tails_cluster_onto_one_representative() {
        let same_tail = "  File \"tests/test_pager.py\", line 4, in test\n    output()\nOSError: [Errno 9] Bad file descriptor";
        let mut response = WorkerResponse {
            results: vec![
                TestResult {
                    failure_detail: Some(format!("frame a\n{same_tail}")),
                    ..failure("t1", false)
                },
                TestResult {
                    failure_detail: Some(format!("frame b, different head\n{same_tail}")),
                    ..failure("t2", false)
                },
                TestResult {
                    failure_detail: Some("AssertionError: 1 != 2".to_string()),
                    ..failure("t3", false)
                },
                failure("t4_no_detail", false),
            ],
            ..Default::default()
        };
        cluster_identical_failures(&mut response);

        assert!(response.results[0].same_failure_as.is_none());
        assert!(
            response.results[0].failure_detail.is_some(),
            "representative keeps detail"
        );
        assert_eq!(
            response.results[1].same_failure_as.as_deref(),
            Some("t1"),
            "{:?}",
            response.results[1]
        );
        assert!(
            response.results[1].failure_detail.is_none(),
            "member's duplicate detail is dropped"
        );
        assert!(
            response.results[2].same_failure_as.is_none(),
            "different tail"
        );
        assert!(
            response.results[3].same_failure_as.is_none(),
            "no detail, no cluster"
        );
        assert!(
            response.results.iter().all(|r| !r.passed),
            "clustering never changes a verdict"
        );
    }

    /// The revert-would-fix proof: a NEW failure whose pass cache holds a
    /// fingerprint for exactly the pre-edit content of all its dependencies
    /// gets the flag; a failure with no such recorded pass does not; and a
    /// STANDING failure never gets it (its failure predates the edit, so
    /// "reverting fixes it" would be exactly the misdirection
    /// previously_failing exists to prevent).
    #[test]
    fn revert_would_fix_requires_a_recorded_pass_on_the_pre_edit_content() {
        let mut graph = DependencyGraph::new();
        let deps = vec!["src/a.py".to_string(), "tests/test_a.py".to_string()];
        graph.record_coverage("tests/test_a.py::test_x", &deps);
        graph.record_coverage("tests/test_a.py::test_never_passed", &deps);
        graph.record_coverage("tests/test_a.py::test_standing_red", &deps);
        let pre_edit_hashes: HashMap<String, String> = [
            ("src/a.py".to_string(), "hash-old".to_string()),
            ("tests/test_a.py".to_string(), "hash-t".to_string()),
        ]
        .into();
        graph.record_file_hashes(pre_edit_hashes.clone());
        // test_x passed on exactly the pre-edit state; test_never_passed
        // has coverage but no recorded pass.
        graph.record_pass(
            "tests/test_a.py::test_x",
            &graph.dependency_index(),
            &pre_edit_hashes,
        );
        graph.record_verdict("tests/test_a.py::test_standing_red", false);
        // ...and the client has been SHOWN that failure (the label now keys
        // off reported-to-client, not merely daemon-known -- see
        // attribute_failures).
        let shown: HashMap<String, bool> =
            [("tests/test_a.py::test_standing_red".to_string(), false)].into();
        graph.reconcile_reported_failures(&shown);

        let mut response = WorkerResponse {
            results: vec![
                failure("tests/test_a.py::test_x", false),
                failure("tests/test_a.py::test_never_passed", false),
                failure("tests/test_a.py::test_standing_red", false),
            ],
            ..Default::default()
        };
        attribute_failures(&graph, &mut response, None);

        assert!(
            response.results[0].reverting_would_fix,
            "known pass on the exact pre-edit dependency content: {:?}",
            response.results[0]
        );
        assert!(
            !response.results[1].reverting_would_fix,
            "no recorded pass means no proof, flag stays off: {:?}",
            response.results[1]
        );
        assert!(
            response.results[2].previously_failing && !response.results[2].reverting_would_fix,
            "a standing failure predates the edit -- never claim reverting fixes it: {:?}",
            response.results[2]
        );
    }

    /// A cached pass proves the test ran green on this dependency content --
    /// but "reverting this change fixes it" is only true if there IS a
    /// change. On a scanned tree with an empty diff (the click pager subset
    /// a blind evaluation ran: zero edits, 61 failures) the same evidence
    /// means order dependence, and claiming a revert would help names a
    /// change that does not exist.
    #[test]
    fn a_run_that_scanned_no_changes_claims_order_dependence_not_a_revert() {
        let mut graph = DependencyGraph::new();
        let deps = vec!["src/a.py".to_string()];
        graph.record_coverage("t.py::flaky_by_order", &deps);
        let hashes: HashMap<String, String> =
            [("src/a.py".to_string(), "hash-same".to_string())].into();
        graph.record_file_hashes(hashes.clone());
        let index = graph.dependency_index();
        graph.record_pass("t.py::flaky_by_order", &index, &hashes);

        // A real scan of a tree whose content matches the recorded baseline:
        // nothing changed.
        let unchanged = WorkingTreeScan {
            hashes,
            blocks: HashMap::new(),
        };
        let mut response = WorkerResponse {
            results: vec![failure("t.py::flaky_by_order", false)],
            ..Default::default()
        };
        attribute_failures(&graph, &mut response, Some(&unchanged));
        assert!(
            !response.results[0].reverting_would_fix,
            "there is no change to revert: {:?}",
            response.results[0]
        );
        assert!(
            response.results[0].passed_on_this_content,
            "the cached pass still means something -- order dependence: {:?}",
            response.results[0]
        );

        // The same test on a tree that DID change keeps the revert claim.
        let changed_hashes: HashMap<String, String> =
            [("src/a.py".to_string(), "hash-edited".to_string())].into();
        let edited = WorkingTreeScan {
            hashes: changed_hashes,
            blocks: HashMap::new(),
        };
        let mut response = WorkerResponse {
            results: vec![failure("t.py::flaky_by_order", false)],
            ..Default::default()
        };
        attribute_failures(&graph, &mut response, Some(&edited));
        assert!(
            response.results[0].reverting_would_fix && !response.results[0].passed_on_this_content,
            "a real edit gets the real claim: {:?}",
            response.results[0]
        );
    }

    fn summary_with(failures: Vec<TestResult>) -> ClientResponse {
        ClientResponse::RunResult(RunSummary {
            selected: failures.len(),
            total: failures.len(),
            passed: 0,
            failed: failures.len(),
            failures,
            fallback_reason: None,
            cached: 0,
            cached_test_ids: vec![],
            flaky_test_ids: vec![],
            verified_full_runs: None,
            selection_alarm: None,
            missing_targets: vec![],
            changed_files: vec![],
            speculative: false,
            executed_test_ids: vec![],
            ..Default::default()
        })
    }

    fn unwrap_summary(response: ClientResponse) -> RunSummary {
        match response {
            ClientResponse::RunResult(s) => s,
            ClientResponse::Error { message } => panic!("unexpected error: {message}"),
        }
    }

    #[test]
    fn already_known_failures_still_count_as_verification() {
        let dir = std::env::temp_dir().join(format!("nitro-score-known-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut graph = DependencyGraph::new();
        let scored = unwrap_summary(score_full_run(
            &dir,
            &mut graph,
            summary_with(vec![failure("test_a.py::test_old_red", true)]),
            Some(&HashSet::new()),
        ));
        assert_eq!(
            scored.verified_full_runs,
            Some(1),
            "a standing failure was already reported by selective runs -- the full run \
             CONFIRMS selection rather than indicting it: {scored:?}"
        );
        assert!(scored.selection_alarm.is_none(), "{scored:?}");
    }

    #[test]
    fn a_new_failure_selection_would_have_caught_blocks_the_count_without_alarm() {
        let dir = std::env::temp_dir().join(format!("nitro-score-caught-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut graph = DependencyGraph::new();
        let would: HashSet<String> = ["test_a.py::test_new_red".to_string()].into();
        let scored = unwrap_summary(score_full_run(
            &dir,
            &mut graph,
            summary_with(vec![failure("test_a.py::test_new_red", false)]),
            Some(&would),
        ));
        assert_eq!(
            scored.verified_full_runs,
            Some(0),
            "a new failure is not a verification: {scored:?}"
        );
        assert!(
            scored.selection_alarm.is_none(),
            "selection would have selected it -- an ordinary failing edit, not a miss: {scored:?}"
        );
    }

    #[test]
    fn a_new_failure_selection_would_have_missed_raises_the_alarm() {
        let dir = std::env::temp_dir().join(format!("nitro-score-missed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut graph = DependencyGraph::new();
        let would: HashSet<String> = HashSet::new();
        let scored = unwrap_summary(score_full_run(
            &dir,
            &mut graph,
            summary_with(vec![failure("test_a.py::test_new_red", false)]),
            Some(&would),
        ));
        assert_eq!(scored.verified_full_runs, Some(0), "{scored:?}");
        let alarm = scored
            .selection_alarm
            .as_deref()
            .expect("the one signature that means selection missed a dependency");
        assert!(alarm.contains("test_a.py::test_new_red"), "{alarm}");
    }
}

/// The two blind-eval trust defects, pinned at the unit level: the daemon
/// learning a verdict in the background is not the same event as the client
/// being told, and everything here tests the seam between the two. See
/// `DependencyGraph::reported_failing` and `finalize_client_summary`.
#[cfg(test)]
mod client_boundary_tests {
    use super::*;
    use nitro_core::protocol::{BackgroundRunNote, RunSummary, TestResult, WorkerResponse};

    fn failure(id: &str) -> TestResult {
        TestResult {
            id: id.to_string(),
            passed: false,
            duration_ms: 1,
            failure_detail: None,
            flaky: false,
            previously_failing: false,
            known_failing_before: false,
            suspect_changes: vec![],
            reverting_would_fix: false,
            passed_on_this_content: false,
            same_failure_as: None,
            executed: true,
        }
    }

    fn shown_failing(id: &str) -> HashMap<String, bool> {
        [(id.to_string(), false)].into()
    }

    /// The eval's mislabeled regression: with `.testmondata-wal` churn in the
    /// tree, a speculative run discovered 16 brand-new failures (recording
    /// them into `failing_tests`) before the client's own fallback run --
    /// which then called them "(already failing before this change)". The
    /// client-facing label must key off what the client was SHOWN.
    #[test]
    fn a_daemon_known_but_never_reported_failure_is_labeled_new_to_the_client() {
        let mut graph = DependencyGraph::new();
        graph.record_coverage("t.py::shown", &["src/a.py".to_string()]);
        graph.record_coverage("t.py::background_only", &["src/a.py".to_string()]);
        // Both failing as far as the daemon knows...
        graph.record_verdict("t.py::shown", false);
        graph.record_verdict("t.py::background_only", false);
        // ...but only one was ever in a client response.
        graph.reconcile_reported_failures(&shown_failing("t.py::shown"));

        let mut response = WorkerResponse {
            results: vec![failure("t.py::shown"), failure("t.py::background_only")],
            ..Default::default()
        };
        attribute_failures(&graph, &mut response, None);

        assert!(
            response.results[0].previously_failing,
            "{:?}",
            response.results[0]
        );
        assert!(
            !response.results[1].previously_failing,
            "the client never saw this failure -- it is NEWS: {:?}",
            response.results[1]
        );
        assert!(
            response.results[1].known_failing_before,
            "the trust ledger's view is daemon knowledge, which did know: {:?}",
            response.results[1]
        );
    }

    /// The eval's confirmed false green: 61 failures shown once, cleared by
    /// a background full run, and the very next bare `nitro run` answering
    /// "0 selected, 0 passed, 0 failed" as if they had never existed. A
    /// resolution must be announced -- exactly once.
    #[test]
    fn a_background_resolved_failure_is_announced_once_never_silently_dropped() {
        let mut graph = DependencyGraph::new();
        graph.record_coverage("t.py::red", &["src/a.py".to_string()]);
        graph.record_verdict("t.py::red", false);
        graph.reconcile_reported_failures(&shown_failing("t.py::red"));
        // A background run (never through the client boundary) sees it pass.
        graph.record_verdict("t.py::red", true);

        // The next bare run selects nothing -- previously the silent 0/0/0.
        let mut summary = RunSummary::default();
        finalize_client_summary(&mut graph, &mut summary);
        assert_eq!(
            summary.background_resolved,
            vec!["t.py::red".to_string()],
            "a reported failure that quietly started passing must be announced"
        );

        let mut second = RunSummary::default();
        finalize_client_summary(&mut graph, &mut second);
        assert!(
            second.background_resolved.is_empty(),
            "announced once, then done: {second:?}"
        );
    }

    /// A pass this response itself shows needs no second announcement -- the
    /// agent fixed the code, this run re-ran the test, "passed" is the whole
    /// story.
    #[test]
    fn a_pass_shown_by_this_response_is_not_double_announced() {
        let mut graph = DependencyGraph::new();
        graph.record_coverage("t.py::red", &["src/a.py".to_string()]);
        graph.record_verdict("t.py::red", false);
        graph.reconcile_reported_failures(&shown_failing("t.py::red"));
        graph.record_verdict("t.py::red", true);

        let mut summary = RunSummary {
            selected: 1,
            passed: 1,
            executed_test_ids: vec!["t.py::red".to_string()],
            ..Default::default()
        };
        finalize_client_summary(&mut graph, &mut summary);
        assert!(
            summary.background_resolved.is_empty(),
            "it passed IN this response -- announcing it again is a second claim: {summary:?}"
        );
        assert!(
            !graph.reported_failing_contains("t.py::red"),
            "shown passing, so it leaves the reported set"
        );
    }

    /// The wholesale-sync trap: a targeted run's response says nothing about
    /// tests outside its targets, so it must neither mark a
    /// background-discovered failure as "shown" nor un-report a still-red
    /// one it didn't run.
    #[test]
    fn a_targeted_response_says_nothing_about_tests_outside_its_targets() {
        let mut graph = DependencyGraph::new();
        for id in ["t.py::reported_red", "t.py::background_red", "t.py::target"] {
            graph.record_coverage(id, &["src/a.py".to_string()]);
        }
        graph.record_verdict("t.py::reported_red", false);
        graph.reconcile_reported_failures(&shown_failing("t.py::reported_red"));
        // Background work discovers another failure the client never saw.
        graph.record_verdict("t.py::background_red", false);

        // Client runs an unrelated target, which passes.
        let mut summary = RunSummary {
            selected: 1,
            passed: 1,
            executed_test_ids: vec!["t.py::target".to_string()],
            ..Default::default()
        };
        finalize_client_summary(&mut graph, &mut summary);

        assert!(summary.background_resolved.is_empty(), "{summary:?}");
        assert!(
            graph.reported_failing_contains("t.py::reported_red"),
            "still red, still reported -- untouched by an unrelated response"
        );
        assert!(
            !graph.reported_failing_contains("t.py::background_red"),
            "never in any response, so never marked as shown"
        );
    }

    /// The consumable-delta note: recorded by a background run, delivered on
    /// the next zero-selected client response, consumed either way.
    #[test]
    fn the_background_note_is_delivered_on_a_zero_selected_response_and_consumed() {
        let mut graph = DependencyGraph::new();
        graph.record_background_run(BackgroundRunNote {
            changed_files: vec!["src/a.py".to_string()],
            selected: 254,
            failed: 0,
            run_all: false,
        });

        let mut summary = RunSummary::default();
        finalize_client_summary(&mut graph, &mut summary);
        let note = summary
            .background_note
            .expect("a 0-selected response carries the note");
        assert_eq!(note.selected, 254);
        assert!(
            graph.last_background_run().is_none(),
            "consumed at the boundary"
        );

        // A response with real work of its own consumes the note silently.
        graph.record_background_run(BackgroundRunNote {
            changed_files: vec![],
            selected: 3,
            failed: 0,
            run_all: false,
        });
        let mut busy = RunSummary {
            selected: 3,
            passed: 3,
            ..Default::default()
        };
        finalize_client_summary(&mut graph, &mut busy);
        assert!(busy.background_note.is_none(), "{busy:?}");
        assert!(graph.last_background_run().is_none());
    }
}
