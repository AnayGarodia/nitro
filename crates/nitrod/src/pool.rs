//! A small pool of warm `nitro_worker` processes, so a large selected test set
//! is executed across several CPU cores instead of one.
//!
//! This is the shared seam for EXECUTION, exactly as `crate::run` is the shared
//! seam for SELECTION. Both entry points go through it: the daemon
//! (`server::handle_run_with_timeout`), which keeps one pool per project alive
//! across requests under an async lock, and `nitro-cli`'s one-shot
//! `nitro run --no-daemon`, which spawns a pool, runs one batch, and shuts it
//! down. A CI job running a large impacted selection has exactly the same work
//! to spread over exactly the same cores as a daemon request does -- more, if
//! anything, since it never gets the warm-daemon advantage at all -- so the
//! partitioning and sizing rules live here once rather than in the daemon only.
//! What stays different between the two callers is only the process lifecycle
//! around the pool (long-lived and evictable vs. spawn-run-shutdown), which is
//! the same boundary `crate::run`'s module doc draws.
//!
//! This changes only HOW an already-decided run is executed. It never touches
//! WHAT the run is: a selective run's IDs come entirely from
//! `DependencyGraph::impacted_tests`, and this module receives them as a finished
//! list; a fallback run is a decision `crate::run::plan` has already made, and
//! this module only makes it finish sooner.
//!
//! The one thing it must get exactly right is aggregation: every dispatched test
//! ID must come back exactly once, with its own pass/fail outcome and its own
//! coverage, so the merged response is indistinguishable from what one worker
//! running the whole batch sequentially would have produced. `merge_responses`
//! and `partition_test_ids` are pure functions for that reason -- they are the
//! part worth testing directly rather than only end to end.
//!
//! # Where a fallback run's test IDs come from, and why it has to be this way
//!
//! A fallback run ("the graph could not establish confident coverage for
//! something that changed, so run everything") reaches this module as
//! `test_ids: None`, which has always meant "hand pytest no targets and let it
//! discover the suite itself". That is a completeness GUARANTEE, not merely a
//! convenience: whatever pytest would run, runs. Partitioning needs a concrete
//! list to split, so this module has to produce one -- and the only list that
//! preserves that guarantee is one pytest itself produces from the identical
//! discovery, live, immediately before the run (`WarmWorker::collect_tests`, and
//! `nitro_worker`'s `_collect_tests` for what it does and does not accept).
//!
//! What must NEVER be used here is the graph's own record of the tests it has
//! seen. A graph is a memory of past runs: a test function added since the last
//! run, or a whole new test file, is by construction absent from it. Partitioning
//! against that list would silently drop exactly those tests from the one run
//! whose entire purpose is to be complete -- converting a safe fallback into an
//! incomplete one, in the direction this project exists to prevent. The graph is
//! not consulted from this module at all; it is not even reachable from here.
//!
//! And when the live collection is anything less than fully trustworthy, this
//! module does not partition at all: it runs the original `test_ids: None` on the
//! primary worker, exactly as before. Uncertainty resolves toward the slower,
//! already-proven behaviour. `classify_probe` is where that decision lives, as a
//! pure function, for the same reason `merge_responses` is one.

use crate::worker::WarmWorker;
use nitro_core::protocol::WorkerResponse;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// Hard ceiling on pool size, independent of how many cores the machine has.
///
/// A dev machine with 64 cores has no business spawning 64 Python interpreters
/// for a test selection: each one costs its own resident interpreter plus its own
/// `pytest`/`coverage` import (tens of MB and a few hundred ms), the daemon keeps
/// them alive for the whole session, and the wall-clock return on the 9th through
/// 64th worker is close to nothing for the selection sizes an agent's edit/rerun
/// loop actually produces (typically a handful to a few hundred tests). 8 also
/// keeps the pool from monopolising the machine the agent is working on.
///
/// That reasoning was written when the pool only ever ran SELECTIONS, so pooling
/// the full-suite fallback -- the largest batch nitro ever runs, and the case where
/// extra workers would earn their keep if they ever did -- is exactly the change
/// that could have invalidated it. It was re-measured rather than assumed.
/// `fallback_wall_clock_against_pool_width` runs a 320-test fallback at each width;
/// on a 10-core machine (mean of two runs each):
///
/// ```text
///  1 worker   20011ms  1.00x      8 workers   6615ms  3.02x
///  2 workers  16499ms  1.21x     10 workers   7647ms  2.62x
///  4 workers  12864ms  1.56x     12 workers   7048ms  2.84x
///                                16 workers   5822ms  3.44x
/// ```
///
/// The cap stays at 8 because past it the curve is not a curve. It is
/// non-monotonic -- 10 and 12 both measured WORSE than 8, while 16 measured 12%
/// better -- and the run-to-run variance measured in the same session on a fixed
/// 8-worker configuration was larger than any of those gaps (three consecutive
/// runs of one config: 6521 / 9193 / 7576ms, a 40% spread). So nothing above 8 is
/// distinguishable from noise here, and the honest reading is "no evidence to
/// raise it", not "proved flat".
///
/// The measurement also cannot speak for a bigger machine: past ~10 these widths
/// are oversubscribing 10 cores, so they say nothing about whether 16 workers
/// would help on a 32-core box. `NITRO_MAX_WORKERS` is clamped by this constant,
/// so raising the ceiling for such a machine is a one-line change here backed by a
/// measurement on that machine -- which is the right way round, since the evidence
/// available today does not support it.
const MAX_POOL_WORKERS: usize = 8;

/// Ceiling for an EXPLICIT `NITRO_MAX_WORKERS` override, higher than the
/// default cap on purpose: the 8-worker evidence above was measured on a
/// 10-core machine and says nothing about a 32-core box, so a user who has
/// measured their own machine can opt past 8 -- but the DEFAULT stays
/// evidence-bound at `MAX_POOL_WORKERS`, and nothing raises it silently.
const MAX_POOL_WORKERS_EXPLICIT: usize = 32;

/// Below this many selected tests, run everything on the single primary worker.
///
/// Splitting a batch is not free even when every worker is already warm: each
/// partition is its own `pytest.main()` invocation, and each invocation pays
/// pytest's own per-run fixed cost (config/conftest loading, collection, plugin
/// registration) plus this worker's coverage setup, measured at roughly 100-200ms
/// on a small project. So a 2-worker split adds about one extra fixed cost and can
/// only earn it back if the tests themselves take longer than that in aggregate.
/// At 12 tests the batch has to be averaging more than ~15-30ms per test to break
/// even, which is where a real (non-trivial) suite sits; below that the split is
/// a wash or a small loss. See the timing evidence in this feature's report: a
/// 12-test trivial fixture is measurably *slower* pooled, which is precisely why
/// the floor is not lower.
const MIN_TESTS_FOR_POOL: usize = 12;

/// Never give a worker less than this many tests. Combined with the floor above,
/// this is what stops a 13-test selection from being sprayed across 8 processes:
/// the per-invocation fixed cost is paid per worker, so tiny partitions are pure
/// overhead. 6 keeps each partition's own fixed cost comfortably below the work
/// it is doing for a suite of any realistic per-test duration.
const MIN_TESTS_PER_WORKER: usize = 6;

/// How many workers a run may use, and when a run is big enough to be worth
/// splitting at all.
// No longer `Copy` since the durations snapshot joined: callers that used to
// rely on implicit copies now clone explicitly, which is the honest cost --
// the map is real data, not a handful of integers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PoolConfig {
    pub max_workers: usize,
    pub min_tests_for_pool: usize,
    pub min_tests_per_worker: usize,
    /// Keep whole files atomic when partitioning (`NITRO_SPLIT=file`). Default
    /// false: split at function granularity, xdist-`--dist load` semantics --
    /// see `partition_test_ids`'s doc for the measured reason.
    pub file_atomic_split: bool,
    /// Recorded per-test durations (ms) from the project's graph, snapshotted
    /// by the dispatch site that has the graph in scope. Consumed only by
    /// `partition_test_ids` to weigh the packing; empty means "weigh by
    /// count", the exact pre-duration behavior. Lives on the config rather
    /// than as another `run_tests` parameter because every constructor of a
    /// config already sits next to a loaded graph, and the pool itself must
    /// never need graph access.
    pub durations: HashMap<String, u64>,
}

impl PoolConfig {
    /// Production configuration: bounded by the machine's own parallelism and by
    /// `MAX_POOL_WORKERS`, overridable with `NITRO_MAX_WORKERS`.
    ///
    /// `NITRO_MAX_WORKERS=1` (or 0, which clamps to 1) disables pooling entirely
    /// and restores the exact single-worker path, so there is always a way to turn
    /// this feature off in the field without downgrading.
    pub fn from_env() -> Self {
        let cores = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1);
        let default_max = cores.clamp(1, MAX_POOL_WORKERS);
        let max_workers = match std::env::var("NITRO_MAX_WORKERS") {
            Ok(raw) => raw
                .trim()
                .parse::<usize>()
                .unwrap_or(default_max)
                .clamp(1, MAX_POOL_WORKERS_EXPLICIT),
            Err(_) => default_max,
        };
        Self {
            max_workers,
            min_tests_for_pool: MIN_TESTS_FOR_POOL,
            min_tests_per_worker: MIN_TESTS_PER_WORKER,
            file_atomic_split: matches!(
                std::env::var("NITRO_SPLIT").as_deref().map(str::trim),
                Ok("file")
            ),
            durations: HashMap::new(),
        }
    }

    /// The single-worker configuration -- exactly the pre-pooling behaviour: one
    /// warm process, one `pytest.main()`, no partitioning, no warm-up ping.
    ///
    /// Two callers: tests that pin the single-worker path without touching a
    /// process-wide environment variable that concurrently-running tests would
    /// race on, and the daemon's idle verification -- the trust anchor must run
    /// in the suite's own order, immune to failures manufactured by nitro's own
    /// partitioning (click's pager tests fail in a parallel split and pass
    /// serially). Users disable pooling in the field with `NITRO_MAX_WORKERS=1`.
    pub fn single() -> Self {
        Self {
            max_workers: 1,
            min_tests_for_pool: MIN_TESTS_FOR_POOL,
            min_tests_per_worker: MIN_TESTS_PER_WORKER,
            file_atomic_split: false,
            durations: HashMap::new(),
        }
    }

    /// How many workers this specific batch should be spread over.
    ///
    /// `groups` is the number of distinct partition groups in the batch
    /// (`distinct_group_count` -- test functions by default, whole files under
    /// `NITRO_SPLIT=file`), not the number of tests: partitioning never splits a
    /// group across workers (see `partition_test_ids`), so a batch whose tests
    /// all share one group can only ever occupy one worker, and asking for more
    /// would leave workers with empty partitions.
    pub fn workers_for(&self, test_count: usize, groups: usize) -> usize {
        if test_count < self.min_tests_for_pool || self.max_workers <= 1 || groups <= 1 {
            return 1;
        }
        let by_size = test_count / self.min_tests_per_worker.max(1);
        self.max_workers.min(by_size).min(groups).max(1)
    }
}

/// Split `test_ids` into at most `workers` partitions.
///
/// Two properties are load-bearing, both pinned by tests below:
///
/// - **Disjoint and complete.** Every input ID appears in exactly one partition.
///   That is what makes concatenating the partitions' results and extending their
///   coverage maps a correct merge: no key can collide, so nothing can be
///   overwritten, dropped, or double-counted.
/// - **Never splits a parametrized test function.** All node IDs sharing the same
///   pre-`[param]` prefix go to the same worker, so one function's cases report
///   from one process, in their original order.
///
/// Splitting oversized files -- and ONLY oversized files -- is the point. An
/// earlier version kept every FILE atomic, reasoning that module-scoped fixtures
/// should set up once and that a file's tests should keep their in-file order.
/// Measured against a real repo (click, 1931 tests), that reasoning had a price
/// the docstring never stated: `tests/test_options.py` alone holds 33% of the
/// suite, so the slowest partition could never go below a third of the whole run
/// and the 8-worker pool delivered 2.0x instead of the ~4x the balance math
/// allows. The opposite extreme was measured too, and rejected: partitioning at
/// pure function granularity (every test its own group, LPT over ~1000 tiny
/// groups) interleaves every FILE across every worker, so each worker imports
/// and collects nearly the whole test tree -- on the same click selection that
/// made the pooled run SLOWER (8.6s) than the file-atomic 4.9s it was meant to
/// beat. Locality is worth as much as balance.
///
/// So: group by file, and subdivide only a file whose tests exceed the target
/// partition size (`ceil(total / workers)`), into CONSECUTIVE runs of whole
/// test functions (a parametrized function's cases never split). Ordinary files
/// keep exactly the old semantics -- one process, module fixtures set up once,
/// in-file order. A dominant file pays module-fixture setup once per chunk, the
/// same trade pytest-xdist's `--dist load` makes for every file all the time;
/// tests that depend on an earlier sibling in the same file can newly fail, but
/// selection already reorders by construction, so pooling adds no hazard that
/// selective running did not already carry. `NITRO_SPLIT=file` disables
/// subdivision entirely for a repo that needs whole files atomic.
///
/// Assignment is heaviest-group-first onto the least-loaded worker (the standard
/// LPT bin-packing heuristic), which balances the partitions far better than
/// round-robin when one group holds most of the load -- and the run's wall clock
/// is the slowest partition, so balance is the only thing that matters here.
/// Ties break on the group's first-appearance index, so the output is fully
/// deterministic for a given input.
///
/// `durations` is the graph's recorded per-test execution time in milliseconds
/// (`DependencyGraph::test_durations`). When it has an entry for at least one
/// of the batch's IDs, groups are weighed by the SUM of their tests' durations
/// instead of by test count, so an 8-second integration test stops counting
/// the same as eighty microtests. Estimation rules for the gaps: a test with
/// no recorded duration takes its file's mean over the recorded ones; a file
/// with none takes the batch-wide mean. Estimates only ever mis-balance a
/// partition, never mis-select -- membership of the batch was decided before
/// this function was called. An empty/irrelevant `durations` map degrades to
/// weight 1 per test, which is byte-identical to the old count-based packing.
pub fn partition_test_ids(
    test_ids: &[String],
    workers: usize,
    file_atomic: bool,
    durations: &HashMap<String, u64>,
) -> Vec<Vec<String>> {
    if workers <= 1 || test_ids.len() <= 1 {
        return if test_ids.is_empty() {
            vec![]
        } else {
            vec![test_ids.to_vec()]
        };
    }

    // Group by file, preserving first-appearance order of the groups and the
    // original order of the IDs inside each group.
    let mut file_order: Vec<String> = Vec::new();
    let mut by_file: HashMap<String, Vec<String>> = HashMap::new();
    for id in test_ids {
        let key = partition_key(id, true).to_string();
        if !by_file.contains_key(&key) {
            file_order.push(key.clone());
        }
        by_file.entry(key).or_default().push(id.clone());
    }

    let weight_of = test_weights(test_ids, &file_order, &by_file, durations);
    let total_weight: u64 = test_ids.iter().map(|id| weight_of[id]).sum();

    // Subdivide any file heavier than one worker's fair share into consecutive
    // chunks of whole test functions. `group_order`/`groups` keep the same shape
    // the LPT pass below has always consumed; a file that needs no subdivision
    // contributes itself as a single group -- and with uniform weights the
    // arithmetic below is exactly the old count-based behavior.
    let target = total_weight.div_ceil(workers as u64);
    let mut group_order: Vec<String> = Vec::new();
    let mut groups: HashMap<String, Vec<String>> = HashMap::new();
    for file in file_order {
        let ids = by_file.remove(&file).unwrap_or_default();
        let file_weight: u64 = ids.iter().map(|id| weight_of[id]).sum();
        if file_atomic || file_weight <= target {
            group_order.push(file.clone());
            groups.insert(file, ids);
            continue;
        }
        let mut chunk: Vec<String> = Vec::new();
        let mut chunk_weight = 0u64;
        let mut chunk_index = 0usize;
        let mut i = 0usize;
        while i < ids.len() {
            // One whole test function's worth of consecutive IDs (its
            // parametrized cases share a pre-`[` prefix and pytest emits them
            // adjacently, so this walk never separates them).
            let function = partition_key(&ids[i], false).to_string();
            let mut j = i;
            while j < ids.len() && partition_key(&ids[j], false) == function {
                j += 1;
            }
            let function_weight: u64 = ids[i..j].iter().map(|id| weight_of[id]).sum();
            if !chunk.is_empty() && chunk_weight + function_weight > target {
                let key = format!("{file}#chunk{chunk_index}");
                group_order.push(key.clone());
                groups.insert(key, std::mem::take(&mut chunk));
                chunk_weight = 0;
                chunk_index += 1;
            }
            chunk.extend_from_slice(&ids[i..j]);
            chunk_weight += function_weight;
            i = j;
        }
        if !chunk.is_empty() {
            let key = format!("{file}#chunk{chunk_index}");
            group_order.push(key.clone());
            groups.insert(key, chunk);
        }
    }

    let group_weight = |name: &str| -> u64 { groups[name].iter().map(|id| weight_of[id]).sum() };
    let mut indices: Vec<usize> = (0..group_order.len()).collect();
    indices.sort_by(|&a, &b| {
        let w_a = group_weight(&group_order[a]);
        let w_b = group_weight(&group_order[b]);
        w_b.cmp(&w_a).then(a.cmp(&b))
    });

    let bin_count = workers.min(group_order.len());
    // (total weight assigned, group indices in first-appearance order)
    let mut bins: Vec<(u64, Vec<usize>)> = vec![(0, Vec::new()); bin_count];
    for group_index in indices {
        let weight = group_weight(&group_order[group_index]);
        let target = bins
            .iter()
            .enumerate()
            .min_by(|(i, (load_i, _)), (j, (load_j, _))| load_i.cmp(load_j).then(i.cmp(j)))
            .map(|(i, _)| i)
            .unwrap_or(0);
        bins[target].0 += weight;
        bins[target].1.push(group_index);
    }

    bins.into_iter()
        .filter(|(_, group_indices)| !group_indices.is_empty())
        .map(|(_, mut group_indices)| {
            group_indices.sort_unstable();
            group_indices
                .iter()
                .flat_map(|&g| groups[&group_order[g]].iter().cloned())
                .collect()
        })
        .collect()
}

/// The batch must contain at least one test this slow (recorded ms) before
/// duration weighting turns on at all; below it, every test weighs 1 and the
/// packing is byte-identical to the original count-based scheme.
///
/// This gate is a correctness lesson, not a tuning knob. On click (1965
/// tests, max recorded 116ms), enabling weights moved a chunk boundary that
/// count-based packing had kept stable for the whole project's history, and
/// 61 pager tests failed: `test_echo_via_pager.py` silently depends on some
/// EARLIER test having imported `click._termui_impl` (the file fails the
/// same way under plain `pytest tests/test_utils/test_echo_via_pager.py`).
/// That hazard class exists under any partitioning, but weights make it
/// strictly worse in two ways a count split avoids: sub-second suites gain
/// nothing from rebalancing (the per-partition fixed cost dominates any
/// imbalance weights could fix), and recorded durations jitter run to run,
/// so boundaries would MOVE between otherwise-identical runs -- converting a
/// stable hidden dependency into an intermittent one, the most expensive
/// kind of failure to debug. Weighting therefore stays off until the batch
/// demonstrably has the problem weighting exists to solve: at least one
/// test whose runtime dwarfs the fixed costs.
const WEIGHTING_MIN_MAX_DURATION_MS: u64 = 500;

/// Per-test weight for partition balancing: `duration_estimates` when the
/// batch is heterogeneous enough to clear `WEIGHTING_MIN_MAX_DURATION_MS`
/// (see its doc for why), uniform 1 -- the original count-based packing --
/// otherwise.
fn test_weights(
    test_ids: &[String],
    file_order: &[String],
    by_file: &HashMap<String, Vec<String>>,
    durations: &HashMap<String, u64>,
) -> HashMap<String, u64> {
    let heterogeneous = test_ids
        .iter()
        .filter_map(|id| durations.get(id).copied())
        .any(|ms| ms >= WEIGHTING_MIN_MAX_DURATION_MS);
    if !heterogeneous {
        return test_ids.iter().map(|id| (id.clone(), 1)).collect();
    }
    // Quantize PACKING weights to power-of-two buckets. Recorded durations
    // jitter run to run, and the LPT below is deterministic in its weights --
    // so raw-ms weights let a 903ms-then-897ms test reorder the descending
    // sort and MOVE a chunk boundary between otherwise-identical runs, the
    // intermittent variant of the order-dependence hazard the 500ms gate
    // exists for (see its doc). Within a bucket, jitter is invisible and the
    // partitions are byte-stable; only a genuine regime change (a test
    // crossing a power of two) can move a boundary. The ≤2x weight error is
    // noise to LPT balancing, and `duration_estimates` stays raw for the
    // printed per-shard ms (estimates report, packing decides).
    duration_estimates(test_ids, file_order, by_file, durations)
        .into_iter()
        .map(|(id, w)| (id, w.checked_next_power_of_two().unwrap_or(u64::MAX)))
        .collect()
}

/// Best-guess milliseconds per test: recorded duration where the graph has
/// one, the file's mean over recorded siblings where it doesn't, the
/// batch-wide mean for files with no recorded test at all, uniform 1 when
/// nothing is recorded anywhere. Every value is clamped to at least 1 so an
/// instantaneous (0ms) test still counts as work and no group can weigh
/// nothing. Ungated: `weighted_shards` uses this for its printed estimates
/// even when the packing gate kept the split count-based.
fn duration_estimates(
    test_ids: &[String],
    file_order: &[String],
    by_file: &HashMap<String, Vec<String>>,
    durations: &HashMap<String, u64>,
) -> HashMap<String, u64> {
    let recorded: Vec<u64> = test_ids
        .iter()
        .filter_map(|id| durations.get(id).copied())
        .collect();
    if recorded.is_empty() {
        return test_ids.iter().map(|id| (id.clone(), 1)).collect();
    }
    let global_mean = (recorded.iter().sum::<u64>() / recorded.len() as u64).max(1);

    let mut weights = HashMap::with_capacity(test_ids.len());
    for file in file_order {
        let ids = &by_file[file];
        let file_recorded: Vec<u64> = ids
            .iter()
            .filter_map(|id| durations.get(id).copied())
            .collect();
        let file_mean = if file_recorded.is_empty() {
            global_mean
        } else {
            (file_recorded.iter().sum::<u64>() / file_recorded.len() as u64).max(1)
        };
        for id in ids {
            let weight = durations.get(id).copied().unwrap_or(file_mean).max(1);
            weights.insert(id.clone(), weight);
        }
    }
    weights
}

/// `partition_test_ids` plus a per-shard cost estimate, for callers that print
/// shard plans rather than dispatch them (`nitro impact --shards`). The
/// estimate is the sum of the shard's per-test weights -- real milliseconds
/// where the graph recorded them, the same file/batch-mean estimates as the
/// packing where it didn't -- so the number printed is exactly the number the
/// balancing optimized. Function-granularity chunking (not file-atomic) to
/// match what the daemon's own pool would do with the same batch.
pub fn weighted_shards(
    test_ids: &[String],
    shards: usize,
    durations: &HashMap<String, u64>,
) -> Vec<(u64, Vec<String>)> {
    let partitions = partition_test_ids(test_ids, shards, false, durations);
    let mut file_order: Vec<String> = Vec::new();
    let mut by_file: HashMap<String, Vec<String>> = HashMap::new();
    for id in test_ids {
        let key = partition_key(id, true).to_string();
        if !by_file.contains_key(&key) {
            file_order.push(key.clone());
        }
        by_file.entry(key).or_default().push(id.clone());
    }
    let estimates = duration_estimates(test_ids, &file_order, &by_file, durations);
    partitions
        .into_iter()
        .map(|shard| (shard.iter().map(|id| estimates[id]).sum(), shard))
        .collect()
}

/// Fold several partitions' responses into the single response the daemon then
/// treats exactly as it treats a one-worker response.
///
/// Because partitions are disjoint (see `partition_test_ids`), every test ID
/// appears in exactly one response: concatenating `results` and extending
/// `coverage` therefore cannot drop, duplicate, or reattribute anything. Results
/// come out in partition order rather than the order one sequential run would
/// have produced -- the daemon only ever counts them and folds coverage into the
/// graph by ID, so order carries no meaning downstream.
///
/// `error` is the deliberate asymmetry: if ANY partition failed, the whole merged
/// run is an error, and the daemon's existing error path then declines to record
/// coverage or file hashes for it. Reporting a partial success would be worse
/// than the sequential behaviour it replaces -- one worker running the same batch
/// would have failed the entire invocation -- and recording coverage from the
/// partitions that did succeed would let a run that never fully happened advance
/// the hash baseline, silently swallowing the edit it failed to test.
///
/// `missing_test_ids` is a sorted, deduplicated union, and stays populated even
/// when `error` is set: those IDs were each confirmed absent by their own
/// isolated `--collect-only` pass inside whichever worker saw them, which is
/// evidence independent of whatever else went wrong elsewhere in the batch. The
/// daemon prunes them before it acts on `error`, exactly as it already does for a
/// single worker.
pub fn merge_responses(responses: Vec<WorkerResponse>) -> WorkerResponse {
    let mut results = Vec::new();
    let mut coverage = HashMap::new();
    let mut import_coverage: nitro_core::protocol::CoveredLines = HashMap::new();
    let mut missing: Vec<String> = Vec::new();
    let mut errors: Vec<String> = Vec::new();

    for response in responses {
        results.extend(response.results);
        coverage.extend(response.coverage);
        // UNIONED per file, not `extend`ed. Every partition runs its own pytest
        // process, so every partition performs its own collection and reports its
        // own import-time lines for the same files. `extend` would keep whichever
        // partition happened to be last and silently drop the rest, so a function
        // imported through a path only one partition exercised would stop being
        // depended on -- under-selection introduced by the merge rather than by the
        // measurement. The per-test map above has no such problem: its keys are
        // test IDs, and a test belongs to exactly one partition.
        for (file, lines) in response.import_coverage {
            import_coverage.entry(file).or_default().extend(lines);
        }
        missing.extend(response.missing_test_ids);
        if let Some(error) = response.error {
            errors.push(error);
        }
    }

    for lines in import_coverage.values_mut() {
        lines.sort_unstable();
        lines.dedup();
    }

    missing.sort();
    missing.dedup();

    let error = if errors.is_empty() {
        None
    } else {
        Some(errors.join("; "))
    };
    WorkerResponse {
        results,
        coverage,
        import_coverage,
        error,
        missing_test_ids: missing,
        // A merged run is never a collection probe -- probes are answered by one
        // worker and are never partitioned, so no partition can carry this.
        collected_test_ids: None,
    }
}

/// What the primary worker's answer to a collection probe means for how the
/// fallback run should proceed. See `classify_probe`.
#[derive(Debug)]
pub enum ProbeOutcome {
    /// A trustworthy live list of everything pytest would run: partition it.
    Partition(Vec<String>),
    /// The list cannot be trusted, or is too small to be worth splitting. Run the
    /// original `test_ids: None` on the primary worker -- today's behaviour.
    Sequential,
    /// This worker predates the probe: it ignored `collect_only` and ran the whole
    /// suite instead. That IS the sequential fallback, already done, so its result
    /// is the run's result.
    AlreadyRan(Box<WorkerResponse>),
}

/// Decide what a probe response permits, in one place, as a pure function.
///
/// The three branches, and why each resolves the way it does:
///
/// - `collected_test_ids: None` -- the field is ABSENT, which a worker that
///   understands the probe never does (`nitro_worker::_collect_tests` always
///   sends a list, even alongside an error). So this response came from a worker
///   predating the probe, which ignored the flag and executed the whole suite.
///   That is precisely the sequential fallback, so it is returned as the run's
///   result rather than being thrown away and repeated.
/// - `error` set -- the worker ran a collection pass and is reporting that its
///   result is not trustworthy: a module that failed to collect, a session that
///   never reached or completed collection, a non-clean exit code, an exception
///   out of `pytest.main`. Partitioning a list gathered under any of those would
///   risk running less than the whole suite. Sequential.
/// - a trustworthy list -- partition it, unless the pool's own sizing rules say
///   this suite is too small (or too concentrated in too few files) to earn the
///   split, in which case there is nothing to gain and the original
///   `test_ids: None` path is kept.
///
/// Note what is NOT handled here: a transport-level failure of the probe (the
/// worker died, the pipe hit EOF). That is an `Err` from `collect_tests` and must
/// propagate so the daemon evicts the pool -- a worker whose reply may still be in
/// flight cannot then be handed a different command, or that reply would be read
/// as the answer to it. In-band ambiguity degrades to sequential; a missing or
/// failed reply evicts.
pub fn classify_probe(response: WorkerResponse, config: &PoolConfig) -> ProbeOutcome {
    let ids = match response.collected_test_ids {
        None => return ProbeOutcome::AlreadyRan(Box::new(response)),
        Some(_) if response.error.is_some() => return ProbeOutcome::Sequential,
        Some(ids) => ids,
    };
    if config.workers_for(
        ids.len(),
        distinct_group_count(&ids, config.file_atomic_split),
    ) <= 1
    {
        return ProbeOutcome::Sequential;
    }
    ProbeOutcome::Partition(ids)
}

/// Does a probe-derived fallback's result contradict the probe that produced it?
///
/// A probe-derived fallback is the one dispatch in the system where the caller has
/// INDEPENDENT, RECENT evidence about what it dispatched: seconds earlier, a live
/// pytest session collected exactly these node IDs. That makes two of the worker's
/// possible answers not merely surprising but self-contradictory, and this function
/// is where they are refused rather than believed:
///
/// - **Any confirmed-stale ID.** `missing_test_ids` means "pytest looked for this
///   and it is genuinely gone". It cannot be gone; it was collected moments ago.
/// - **Zero results with no error.** A dispatch of N > 0 tests that completes
///   normally and produces no verdict for any of them is not a description of any
///   real run.
///
/// Believing either is expensive in a way that believing an ordinary failure is
/// not, because `missing_test_ids` is a PRUNE instruction: the daemon deletes those
/// tests from the graph, and an errorless empty run also advances the file-hash
/// baseline as though the edit had been tested. So the failure mode is not "this
/// run was wrong", it is "this run was wrong, silently, and destroyed the state
/// that would have caused the next run to notice".
///
/// This exists because that is not hypothetical -- it is precisely what a
/// rootdir-above-cwd project produced before `nitro_worker`'s addressability check
/// (see `_collect_tests`) closed the trigger. This is the second, independent layer:
/// the first stops the known cause, this one stops the SHAPE, so a different cause
/// with the same signature does not have to be predicted in advance to be survived.
///
/// Deliberately NOT applied to a selective run. There, the IDs come from the graph
/// -- a memory of past runs -- and "these tests really are gone" is the ordinary,
/// correct answer that the self-healing prune exists to act on. Only the probe
/// provides evidence recent enough to contradict.
pub fn probe_run_contradicts_the_probe(response: &WorkerResponse, dispatched: &[String]) -> bool {
    if dispatched.is_empty() {
        return false;
    }
    !response.missing_test_ids.is_empty()
        || (response.error.is_none() && response.results.is_empty())
}

/// One project's warm worker processes. `workers[0]` is the primary -- the exact
/// worker the daemon has always had -- and is the only one used for a run too
/// small to be worth splitting, for a fallback whose live collection could not be
/// trusted, and for the collection probe itself.
pub struct WorkerPool {
    project_path: PathBuf,
    workers: Vec<WarmWorker>,
    /// Prefix for the best-effort warm-up warnings `grow_to` prints to
    /// stderr. This module is shared by two different binaries -- the
    /// `nitrod` daemon and the `nitro` CLI's one-shot `--no-daemon` path
    /// (see this module's doc) -- so a hardcoded `"nitrod:"` would misname
    /// itself when a warning actually fires from inside a `nitro` process.
    /// Each caller passes the name of the binary it's actually running as.
    log_prefix: &'static str,
    /// Every test ID handed to a worker by the most recent `run_tests` call, or
    /// empty if that call dispatched no explicit IDs (a sequential fallback, which
    /// names none).
    ///
    /// Exists because the daemon's error and timeout arms have to invalidate the
    /// cached passes of everything a lost run dispatched (see
    /// `crate::run::invalidate_dispatched`), and since a fallback run's IDs are now
    /// derived HERE -- from a live collection the daemon never sees -- the daemon
    /// can no longer reconstruct that list from the request it made. The pool
    /// records it instead, and the daemon reads it off the evicted pool.
    ///
    /// Set before the first byte is written to any worker, so it is populated even
    /// when the run is cancelled mid-flight by a timeout: the `&mut self` borrow
    /// ends with the dropped future, and mutations made before the cancellation
    /// point stand.
    dispatched: Vec<String>,
}

impl WorkerPool {
    /// Spawn a pool with just the primary worker, and do NOT warm it up.
    ///
    /// Not warming it is the point: this reproduces today's single-worker
    /// behaviour byte for byte, where `spawn` returns immediately and the first
    /// real `run_tests` absorbs the interpreter startup once. Warming it here
    /// would move that cost into the daemon's first request for the project for
    /// no benefit -- the primary is the worker that answers the collection probe,
    /// so on a project's very first run (which always falls back, having no
    /// recorded coverage) that probe absorbs the startup exactly as the first real
    /// run used to, and every worker grown afterwards is warmed before it is given
    /// any work.
    ///
    /// The same holds for the one-shot CI path, which spawns a pool per
    /// invocation: a cold CI cache falls back and runs everything on the
    /// primary, and a warm one runs a selection that only grows the pool if it
    /// is large enough to pay for the extra interpreters.
    ///
    /// `log_prefix` names the binary this call is running inside of (e.g.
    /// `"nitrod"` for the daemon, `"nitro"` for the CLI's one-shot path) --
    /// see the `log_prefix` field doc for why a hardcoded prefix would be
    /// wrong for one of the two callers.
    pub async fn spawn(project_path: &Path, log_prefix: &'static str) -> anyhow::Result<Self> {
        let primary = WarmWorker::spawn(project_path).await?;
        Ok(Self {
            project_path: project_path.to_path_buf(),
            workers: vec![primary],
            log_prefix,
            dispatched: Vec::new(),
        })
    }

    /// The test IDs the most recent `run_tests` call handed to workers -- see the
    /// `dispatched` field. Empty when that call named no explicit IDs, which is
    /// also the correct answer for "nothing was dispatched whose outcome could be
    /// lost".
    pub fn dispatched(&self) -> &[String] {
        &self.dispatched
    }

    /// How many worker processes this pool currently holds. Used by tests to
    /// assert that a small selection really did stay on one worker rather than
    /// quietly spawning a pool it did not need.
    #[cfg(test)]
    pub fn size(&self) -> usize {
        self.workers.len()
    }

    /// Grow the pool to `target` workers, warming every new one before returning.
    ///
    /// Best-effort by design: a worker that fails to spawn or fails its warm-up
    /// round trip is simply not added, and the run proceeds with whatever the pool
    /// does have (down to just the primary). A failure to *add parallelism* is not
    /// a reason to fail a run that the single-worker path would have completed
    /// fine -- this is a speed feature, and degrading to slower-but-correct is
    /// always the right direction. Errors are reported on stderr so a persistently
    /// unspawnable pool is visible rather than merely silent.
    ///
    /// Warming matters as much as spawning. `WarmWorker::spawn` returns as soon
    /// as the OS has forked the process, with none of the startup cost paid yet.
    /// For the daemon's original single worker that was invisible: the first
    /// `run_tests` absorbed it once and every later run was warm. A pool cannot
    /// rely on that -- an unwarmed worker handed a partition would spend its first
    /// few hundred milliseconds importing while its siblings are already running
    /// tests, and since the run waits for the SLOWEST partition, that cost lands
    /// straight on the wall clock the pool exists to reduce.
    ///
    /// The warm-up uses the EXISTING protocol rather than a new ping command:
    /// `RunTests { test_ids: Some(vec![]) }` is already defined, by
    /// `nitro_worker`'s `_run_tests`, as "the diff affects zero tests, run
    /// nothing", and returns an empty response immediately without touching
    /// pytest collection or coverage. A reply to it proves the process reached its
    /// stdin loop, which it can only do after the module-level `import pytest` /
    /// `import coverage` and `main()`'s `_clear_stale_bytecode_cache()` have both
    /// finished -- i.e. exactly the warm state the primary worker reaches on its
    /// own first real run. So pool workers arrive at their first partition in the
    /// same condition, with no change to the daemon<->worker message format.
    ///
    /// Spawning and warming are both done across all new workers at once (all
    /// spawns, then all warm-up commands sent, then all replies read) so N
    /// interpreters import concurrently instead of serially -- growing a pool to 8
    /// costs about one interpreter startup, not eight.
    async fn grow_to(&mut self, target: usize) {
        if target <= self.workers.len() {
            return;
        }

        let mut fresh = Vec::new();
        for _ in self.workers.len()..target {
            match WarmWorker::spawn(&self.project_path).await {
                Ok(worker) => fresh.push(worker),
                Err(e) => eprintln!(
                    "{}: could not spawn an additional pool worker, continuing with a smaller pool: {e}",
                    self.log_prefix
                ),
            }
        }

        // Send every warm-up ping before reading any reply, so the interpreters
        // start up in parallel.
        let mut pending = Vec::new();
        for mut worker in fresh {
            match worker.send_run_tests(Some(vec![])).await {
                Ok(()) => pending.push(worker),
                Err(e) => eprintln!(
                    "{}: a pool worker failed its warm-up, dropping it: {e}",
                    self.log_prefix
                ),
            }
        }
        for mut worker in pending {
            match worker.recv_response().await {
                Ok(response) if response.error.is_none() => self.workers.push(worker),
                Ok(response) => {
                    eprintln!(
                        "{}: a pool worker reported an error during warm-up, dropping it: {:?}",
                        self.log_prefix, response.error
                    )
                }
                Err(e) => eprintln!(
                    "{}: a pool worker failed its warm-up, dropping it: {e}",
                    self.log_prefix
                ),
            }
        }
    }

    /// Run `test_ids`, using the pool if this batch is big enough to earn it.
    ///
    /// `None` -- a fallback run -- first asks the primary worker what pytest would
    /// discover right now, and partitions THAT. See this module's doc for why the
    /// list has to come from a live collection rather than from any remembered
    /// state, and `classify_probe` for the three ways that answer can come back.
    /// When it is anything other than a trustworthy, worth-splitting list, this
    /// runs the original `None` on the primary worker: byte for byte the behaviour
    /// that existed before the probe did.
    ///
    /// An `Err` from here means the pool may be contaminated -- some worker was
    /// sent a command whose reply was never read, and that reply would be picked
    /// up as if it answered the NEXT command. The daemon's response is to evict
    /// the whole pool from its state map, which (with `kill_on_drop`) kills every
    /// process in it. That is deliberately all-or-nothing: partial recovery would
    /// mean reasoning about which pipes are still in sync, and the cost of being
    /// wrong is reporting one run's results as another's. The one-shot CI path
    /// has the same rule for free: it drops the pool rather than shutting it
    /// down gracefully, which kills every process in it.
    pub async fn run_tests(
        &mut self,
        test_ids: Option<Vec<String>>,
        config: &PoolConfig,
    ) -> anyhow::Result<WorkerResponse> {
        self.run_tests_with_args(test_ids, &[], config).await
    }

    /// `run_tests` plus extra runner arguments (today: a `-k` expression from a
    /// targeted `nitro run`), appended to every partition's invocation. Appending
    /// the same filter to each partition is equivalent to filtering the whole
    /// batch: `-k` deselects within whatever IDs a worker was given, so the union
    /// across partitions equals one worker running all IDs with the filter.
    pub async fn run_tests_with_args(
        &mut self,
        test_ids: Option<Vec<String>>,
        extra_args: &[String],
        config: &PoolConfig,
    ) -> anyhow::Result<WorkerResponse> {
        // Cleared first so a previous run's IDs can never be read as this one's by
        // the daemon's error arms. Every early return below therefore reports
        // "nothing dispatched", which is exactly right for all of them: they either
        // dispatched no explicit IDs, or dispatched nothing at all.
        self.dispatched.clear();

        // A run carrying extra runner args (a `-k` expression) stays on the
        // primary worker, sequentially. The filter's match count is unknown
        // before the run, so any pool sizing here would be sized to the
        // UNFILTERED batch -- growing interpreters for tests `-k` then
        // deselects. Agents reach for `-k` precisely when they mean "a small
        // targeted subset", and one warm worker is the right cost for that.
        if !extra_args.is_empty() {
            if let Some(ids) = &test_ids {
                self.dispatched.clone_from(ids);
            }
            return self.workers[0]
                .run_tests_with_args(test_ids, extra_args)
                .await;
        }

        // Whether `ids` below were DERIVED here from a live collection (a fallback
        // run) rather than handed in by the caller. It changes only what happens if
        // the pool then fails to grow: a selection has to run its explicit IDs
        // either way, but a fallback still has its original, strictly safer
        // instruction available -- "no targets, let pytest discover the suite" --
        // and there is no reason to run a snapshot of that on one worker when the
        // real thing costs the same.
        let mut derived_from_probe = false;

        let ids = match test_ids {
            // A fallback run: the graph could not establish confident coverage, so
            // there are no selected IDs to partition. Ask pytest itself what it
            // would run, right now, and partition that.
            None => {
                // Skip the probe entirely when the pool cannot grow: there is
                // nothing a list could buy, and the probe is a real cost (it walks
                // the whole test tree). `NITRO_MAX_WORKERS=1` therefore still
                // restores the exact pre-pooling path, probe included.
                if config.max_workers <= 1 {
                    return self.workers[0].run_tests(None).await;
                }
                // A transport failure here propagates rather than degrading to the
                // sequential path -- see `classify_probe`'s note on why.
                let probe = self.workers[0].collect_tests().await?;
                match classify_probe(probe, config) {
                    ProbeOutcome::Partition(ids) => {
                        derived_from_probe = true;
                        ids
                    }
                    ProbeOutcome::Sequential => return self.workers[0].run_tests(None).await,
                    ProbeOutcome::AlreadyRan(response) => return Ok(*response),
                }
            }
            Some(ids) => ids,
        };

        let groups = distinct_group_count(&ids, config.file_atomic_split);
        let desired = config.workers_for(ids.len(), groups);
        if desired > self.workers.len() {
            self.grow_to(desired).await;
        }
        let effective = desired.min(self.workers.len());
        if effective <= 1 {
            if derived_from_probe {
                return self.workers[0].run_tests(None).await;
            }
            self.dispatched.clone_from(&ids);
            return self.workers[0].run_tests(Some(ids)).await;
        }

        self.dispatched.clone_from(&ids);
        let partitions =
            partition_test_ids(&ids, effective, config.file_atomic_split, &config.durations);
        for (worker, partition) in self.workers.iter_mut().zip(partitions.iter()) {
            worker.send_run_tests(Some(partition.clone())).await?;
        }
        let mut responses = Vec::with_capacity(partitions.len());
        for worker in self.workers.iter_mut().take(partitions.len()) {
            responses.push(worker.recv_response().await?);
        }

        let merged = merge_responses(responses);
        if derived_from_probe && probe_run_contradicts_the_probe(&merged, &self.dispatched) {
            // The run disagrees with the collection that planned it, so neither can
            // be acted on -- and the merged response is the dangerous one to keep,
            // because its `missing_test_ids` is a prune instruction the daemon obeys.
            // Discard it entirely and run the fallback the way it was always run:
            // no targets, one worker, pytest's own discovery. That is both the safe
            // answer and the correct one.
            //
            // Safe to issue here: every partition's reply has already been read
            // above, so no worker is holding an unread response and the pool is not
            // in the contaminated state that would require eviction instead.
            //
            // `dispatched` is cleared first because the sequential run that follows
            // names no IDs, and if IT then fails, the daemon must not invalidate the
            // cached passes of a batch this pool is no longer running.
            eprintln!(
                "nitrod: a pooled fallback of {} test(s) came back contradicting the collection that \
                 planned it ({} reported missing, {} results). Discarding it and re-running the whole \
                 suite sequentially.",
                self.dispatched.len(),
                merged.missing_test_ids.len(),
                merged.results.len()
            );
            self.dispatched.clear();
            return self.workers[0].run_tests(None).await;
        }

        Ok(merged)
    }

    /// Shut every worker in the pool down cleanly (see `WarmWorker::shutdown`),
    /// so a one-shot caller leaves nothing running.
    ///
    /// For the CI path only. The daemon never calls this: it keeps its pools
    /// alive on purpose, and the one case where it does get rid of one -- a
    /// transport failure or a timeout -- is exactly the case where a graceful
    /// shutdown is the wrong move, because a wedged worker may never reach EOF
    /// on its stdin loop and `child.wait()` would then hang the very request
    /// that just timed out. Dropping the pool covers that case instead
    /// (`kill_on_drop`), which is what both callers' error paths do.
    ///
    /// Best-effort per worker: a worker that fails to shut down is skipped
    /// rather than failing the run, since dropping it kills the process anyway
    /// and the run's results are already in hand by the time this is called.
    pub async fn shutdown(self) {
        for worker in self.workers {
            let _ = worker.shutdown().await;
        }
    }
}

/// The unit of work `partition_test_ids` will never split.
///
/// Default (function granularity): the node ID with its `[param]` suffix cut off,
/// so `a.py::TestX::test_y[case-1]` and `[case-2]` share a key while everything
/// else -- other methods of the same class included -- is its own group. pytest
/// only uses `[` in a node ID for parametrization, so cutting at the first `[` is
/// exact for any conventional ID; a repo whose FILE names contain `[` merely gets
/// coarser grouping (the IDs still land in exactly one partition each -- a group
/// key can affect balance, never membership).
///
/// `file_atomic` (opt-in via `NITRO_SPLIT=file`): the file part alone, restoring
/// the earlier whole-file grouping for a repo whose module-scoped fixtures are
/// too expensive to pay once per worker.
fn partition_key(id: &str, file_atomic: bool) -> &str {
    if file_atomic {
        id.split("::").next().unwrap_or(id)
    } else {
        id.split('[').next().unwrap_or(id)
    }
}

fn distinct_group_count(test_ids: &[String], file_atomic: bool) -> usize {
    let mut keys: Vec<&str> = test_ids
        .iter()
        .map(|id| partition_key(id, file_atomic))
        .collect();
    keys.sort_unstable();
    keys.dedup();
    keys.len()
}

#[cfg(test)]
mod tests {
    use super::*;
    use nitro_core::protocol::TestResult;
    use std::collections::HashSet;

    fn ids(specs: &[(&str, usize)]) -> Vec<String> {
        let mut out = Vec::new();
        for (file, count) in specs {
            for i in 0..*count {
                out.push(format!("{file}::test_{i}"));
            }
        }
        out
    }

    /// The point of duration weighting: one slow integration test must not be
    /// binned as if it were one microtest. heavy.py holds a single 9-second
    /// test; a.py and b.py hold four 10ms tests each. Count-based LPT (sizes
    /// 4, 4, 1) puts the heavy test alongside a 4-test file and produces a
    /// ~9s-vs-~40ms split; duration-weighted LPT isolates it.
    #[test]
    fn a_slow_test_gets_a_worker_to_itself_when_durations_say_so() {
        let mut input = vec!["heavy.py::test_slow".to_string()];
        input.extend(ids(&[("a.py", 4), ("b.py", 4)]));
        let mut durations = HashMap::new();
        durations.insert("heavy.py::test_slow".to_string(), 9000u64);
        for id in &input[1..] {
            durations.insert(id.clone(), 10);
        }

        let partitions = partition_test_ids(&input, 2, false, &durations);

        let heavy_partition = partitions
            .iter()
            .find(|p| p.iter().any(|id| id == "heavy.py::test_slow"))
            .expect("the heavy test must land somewhere");
        assert_eq!(
            heavy_partition.len(),
            1,
            "9000ms vs 8x10ms: the heavy test should be alone, got {partitions:?}"
        );

        // And nothing was dropped or duplicated by the weighted path.
        let mut seen: Vec<String> = partitions.iter().flatten().cloned().collect();
        seen.sort();
        let mut expected = input.clone();
        expected.sort();
        assert_eq!(seen, expected);
    }

    /// The heterogeneity gate, pinned by the click incident that created it:
    /// a batch whose slowest recorded test is under
    /// `WEIGHTING_MIN_MAX_DURATION_MS` must partition EXACTLY as the
    /// count-based scheme always did, byte for byte -- otherwise recording
    /// durations (which every run now does) would silently move chunk
    /// boundaries on fast suites, and 61 order-dependent click pager tests
    /// taught us what lives on the other side of a moved boundary.
    #[test]
    fn fast_suites_keep_the_exact_count_based_partitions() {
        let input = ids(&[("a.py", 7), ("b.py", 5), ("c.py", 9), ("d.py", 1)]);
        let mut durations = HashMap::new();
        for (i, id) in input.iter().enumerate() {
            // Realistic fast-suite spread, all below the 500ms gate.
            durations.insert(id.clone(), (i as u64 * 7) % 116);
        }

        let weighted = partition_test_ids(&input, 3, false, &durations);
        let count_based = partition_test_ids(&input, 3, false, &HashMap::new());
        assert_eq!(weighted, count_based);
    }

    /// The jitter half of the click lesson (task #177): when weighting IS
    /// active, run-to-run millisecond noise in recorded durations must not
    /// move chunk boundaries. Packing weights are power-of-two bucketed, so
    /// two recordings of the same suite that differ only within buckets
    /// partition identically -- only a genuine regime change (a test
    /// crossing a power of two) may re-balance.
    #[test]
    fn duration_jitter_within_buckets_never_moves_partition_boundaries() {
        let input = ids(&[("a.py", 6), ("b.py", 6), ("c.py", 6)]);
        let mut run1 = HashMap::new();
        let mut run2 = HashMap::new();
        for (i, id) in input.iter().enumerate() {
            // A heterogeneous spread (600-1450ms, gate open) ...
            let base = 600 + (i as u64 * 50);
            run1.insert(id.clone(), base);
            // ... re-recorded with ±9ms noise that reorders raw-ms sorting
            // (base+9 of one test overtakes base+50-8 of no one, but pairs
            // of near-equal weights DO swap relative order run to run).
            run2.insert(id.clone(), if i % 2 == 0 { base + 9 } else { base - 8 });
        }

        assert_eq!(
            partition_test_ids(&input, 3, false, &run1),
            partition_test_ids(&input, 3, false, &run2),
            "within-bucket duration jitter moved a partition boundary"
        );
    }

    /// Tests without a recorded duration take their file's mean, and files
    /// with no recorded test take the batch mean -- so a partially-recorded
    /// batch still partitions completely and deterministically.
    #[test]
    fn missing_durations_are_estimated_not_fatal() {
        let input = ids(&[("a.py", 4), ("b.py", 4), ("c.py", 4)]);
        // Only one test in a.py has a recording; b.py and c.py have none.
        let durations = HashMap::from([(input[0].clone(), 2000u64)]);

        let partitions = partition_test_ids(&input, 3, false, &durations);

        let mut seen: Vec<String> = partitions.iter().flatten().cloned().collect();
        seen.sort();
        let mut expected = input.clone();
        expected.sort();
        assert_eq!(seen, expected, "estimation must never drop or add a test");
    }

    /// An oversized file's chunk boundaries follow weight, not count: the one
    /// expensive function in a big file is cleaved off on its own rather than
    /// dragging half the file's cheap tests along with it.
    #[test]
    fn chunking_an_oversized_file_splits_at_the_expensive_function() {
        let input = ids(&[("big.py", 10)]);
        let mut durations = HashMap::new();
        durations.insert("big.py::test_0".to_string(), 5000u64);
        for id in &input[1..] {
            durations.insert(id.clone(), 1);
        }

        let partitions = partition_test_ids(&input, 2, false, &durations);

        assert_eq!(partitions.len(), 2, "{partitions:?}");
        let heavy = partitions
            .iter()
            .find(|p| p.iter().any(|id| id == "big.py::test_0"))
            .unwrap();
        assert_eq!(
            heavy,
            &vec!["big.py::test_0".to_string()],
            "the 5000ms function should be its own chunk, got {partitions:?}"
        );
    }

    /// `weighted_shards` reports the same weights the packing used, so the
    /// printed estimate and the balancing can never disagree.
    #[test]
    fn weighted_shards_estimates_sum_the_packed_weights() {
        let mut input = vec!["heavy.py::test_slow".to_string()];
        input.extend(ids(&[("a.py", 4)]));
        let mut durations = HashMap::new();
        durations.insert("heavy.py::test_slow".to_string(), 9000u64);
        for id in &input[1..] {
            durations.insert(id.clone(), 10);
        }

        let shards = weighted_shards(&input, 2, &durations);

        let mut estimates: Vec<u64> = shards.iter().map(|(ms, _)| *ms).collect();
        estimates.sort_unstable();
        assert_eq!(estimates, vec![40, 9000], "{shards:?}");
    }

    #[test]
    fn every_test_id_lands_in_exactly_one_partition() {
        let input = ids(&[("a.py", 7), ("b.py", 5), ("c.py", 9), ("d.py", 1)]);
        let partitions = partition_test_ids(&input, 3, false, &HashMap::new());

        let mut seen: Vec<String> = partitions.iter().flatten().cloned().collect();
        let unique: HashSet<String> = seen.iter().cloned().collect();
        assert_eq!(
            seen.len(),
            unique.len(),
            "a test ID appeared in more than one partition: {partitions:?}"
        );

        seen.sort();
        let mut expected = input.clone();
        expected.sort();
        assert_eq!(
            seen, expected,
            "the partitions must be exactly the input set, nothing dropped or added"
        );
    }

    #[test]
    fn file_atomic_mode_never_splits_a_test_file_across_workers() {
        let input = ids(&[("a.py", 7), ("b.py", 5), ("c.py", 9), ("d.py", 3)]);
        let partitions = partition_test_ids(&input, 4, true, &HashMap::new());

        let mut file_home: HashMap<String, usize> = HashMap::new();
        for (index, partition) in partitions.iter().enumerate() {
            for id in partition {
                let file = id.split("::").next().unwrap().to_string();
                let home = file_home.entry(file.clone()).or_insert(index);
                assert_eq!(
                    *home, index,
                    "{file} was split across workers {home} and {index} under NITRO_SPLIT=file, whose whole \
                     point is that a repo with expensive module-scoped fixtures can keep a file's tests in one \
                     process: {partitions:?}"
                );
            }
        }
    }

    #[test]
    fn one_dominant_file_splits_across_workers_by_default() {
        // The measured case this granularity change exists for: one file holding
        // a third of the suite (click's tests/test_options.py, 646 of 1931) used
        // to pin the slowest partition at that file's full size, capping an
        // 8-worker pool at ~2x. Function-level groups must spread it out.
        let input = ids(&[("big.py", 60), ("b.py", 10), ("c.py", 10)]);
        let partitions = partition_test_ids(&input, 4, false, &HashMap::new());
        assert_eq!(partitions.len(), 4);
        let largest = partitions.iter().map(|p| p.len()).max().unwrap();
        assert!(
            largest <= 21,
            "80 tests over 4 workers must balance to ~20 per worker, not stack big.py's 60 on one: {largest}"
        );
    }

    #[test]
    fn a_parametrized_functions_cases_always_share_a_worker() {
        let mut input = Vec::new();
        for case in 0..30 {
            input.push(format!("a.py::test_p[case-{case}]"));
        }
        for i in 0..30 {
            input.push(format!("b.py::test_{i}"));
        }
        let partitions = partition_test_ids(&input, 4, false, &HashMap::new());

        let mut home: HashMap<&str, usize> = HashMap::new();
        for (index, partition) in partitions.iter().enumerate() {
            for _ in partition.iter().filter(|id| id.contains("test_p[")) {
                let previous = home.entry("a.py::test_p").or_insert(index);
                assert_eq!(
                    *previous, index,
                    "one parametrized function's cases were split across workers {previous} and {index}: {partitions:?}"
                );
            }
        }
    }

    #[test]
    fn partitioning_is_deterministic_and_balanced() {
        let input = ids(&[("a.py", 10), ("b.py", 2), ("c.py", 3), ("d.py", 5)]);
        let first = partition_test_ids(&input, 3, true, &HashMap::new());
        let second = partition_test_ids(&input, 3, true, &HashMap::new());
        assert_eq!(
            first, second,
            "the same input must always partition the same way"
        );

        // File-atomic mode, 20 tests over 3 workers, with the largest single
        // file holding 10: the biggest partition cannot be better than that 10,
        // and LPT must actually reach it rather than stacking groups onto one
        // worker.
        let largest = first.iter().map(|p| p.len()).max().unwrap();
        assert_eq!(
            largest, 10,
            "expected the longest-first assignment to balance to the largest file: {first:?}"
        );
    }

    #[test]
    fn file_atomic_mode_keeps_a_one_file_batch_on_one_worker() {
        let input = ids(&[("a.py", 40)]);
        let partitions = partition_test_ids(&input, 8, true, &HashMap::new());
        assert_eq!(
            partitions.len(),
            1,
            "under NITRO_SPLIT=file a single file cannot be split, so it must produce exactly one partition"
        );
        assert_eq!(
            partitions[0], input,
            "and that partition must keep the file's tests in their original order"
        );
    }

    #[test]
    fn a_single_worker_partition_is_the_whole_batch_unchanged() {
        let input = ids(&[("a.py", 4), ("b.py", 4)]);
        assert_eq!(
            partition_test_ids(&input, 1, false, &HashMap::new()),
            vec![input.clone()]
        );
        assert_eq!(
            partition_test_ids(&[], 4, false, &HashMap::new()),
            Vec::<Vec<String>>::new()
        );
    }

    #[test]
    fn pool_size_never_exceeds_the_work_available() {
        let config = PoolConfig {
            max_workers: 8,
            min_tests_for_pool: 12,
            min_tests_per_worker: 6,
            file_atomic_split: false,
            durations: HashMap::new(),
        };

        // Too few tests to be worth any split at all.
        assert_eq!(config.workers_for(2, 2), 1);
        assert_eq!(config.workers_for(11, 11), 1);

        // At the floor: 12 tests / 6 per worker = 2.
        assert_eq!(config.workers_for(12, 12), 2);

        // Never more workers than there are test files, since a file is never split.
        assert_eq!(config.workers_for(100, 3), 3);
        assert_eq!(config.workers_for(100, 1), 1);

        // Never more than the configured cap, however large the batch.
        assert_eq!(config.workers_for(10_000, 10_000), 8);

        // min_tests_per_worker keeps small-but-eligible batches off a wide pool.
        assert_eq!(config.workers_for(13, 13), 2);
        assert_eq!(config.workers_for(30, 30), 5);
    }

    #[test]
    fn a_single_worker_config_never_pools() {
        let config = PoolConfig::single();
        assert_eq!(config.workers_for(10_000, 10_000), 1);
    }

    fn result(id: &str, passed: bool) -> TestResult {
        TestResult {
            id: id.to_string(),
            passed,
            duration_ms: 1,
            failure_detail: None,
            flaky: false,
            previously_failing: false,
            known_failing_before: false,
            suspect_changes: vec![],
            reverting_would_fix: false,
            passed_on_this_content: false,
            same_failure_as: None,
            // These are merge/partition tests: `executed` plays no part in either,
            // but a result that really ran is the honest default for a fixture
            // standing in for one pytest produced.
            executed: true,
        }
    }

    fn probe(collected: Option<Vec<String>>, error: Option<&str>) -> WorkerResponse {
        WorkerResponse {
            results: vec![],
            coverage: HashMap::new(),
            import_coverage: HashMap::new(),
            error: error.map(|e| e.to_string()),
            missing_test_ids: vec![],
            collected_test_ids: collected,
        }
    }

    fn wide_config() -> PoolConfig {
        PoolConfig {
            max_workers: 4,
            min_tests_for_pool: 12,
            min_tests_per_worker: 6,
            file_atomic_split: false,
            durations: HashMap::new(),
        }
    }

    #[test]
    fn a_trustworthy_collection_is_partitioned() {
        let collected = ids(&[("a.py", 10), ("b.py", 10), ("c.py", 10)]);
        match classify_probe(probe(Some(collected.clone()), None), &wide_config()) {
            ProbeOutcome::Partition(ids) => assert_eq!(ids, collected),
            other => panic!("expected the live list to be partitioned, got {other:?}"),
        }
    }

    /// The safety rule of the whole feature: a collection the worker could not
    /// vouch for must never be partitioned. Uncertainty resolves to the sequential
    /// `test_ids: None` path, which is pytest's own proven full-suite behaviour --
    /// not to a list that might be missing a test.
    #[test]
    fn a_collection_the_worker_could_not_vouch_for_is_never_partitioned() {
        let plenty = ids(&[("a.py", 50), ("b.py", 50), ("c.py", 50)]);
        let outcome = classify_probe(
            probe(Some(plenty), Some("a collect report failed")),
            &wide_config(),
        );
        assert!(
            matches!(outcome, ProbeOutcome::Sequential),
            "an errored probe must run sequentially however many IDs it managed to gather, got {outcome:?}"
        );
    }

    /// A worker predating the probe ignores `collect_only` and runs the whole suite,
    /// so its response is not a collection at all -- it is the completed sequential
    /// fallback. Recognised by the ABSENT field (never an empty list, which a
    /// probe-aware worker does send), and returned as the run's result rather than
    /// thrown away and repeated.
    #[test]
    fn a_worker_that_ran_the_suite_instead_of_collecting_has_its_run_used_as_the_result() {
        let mut ran = probe(None, None);
        ran.results = vec![result("a.py::test_0", true), result("a.py::test_1", false)];
        ran.coverage = HashMap::from([(
            "a.py::test_0".to_string(),
            HashMap::from([("a.py".to_string(), vec![1u32])]),
        )]);

        match classify_probe(ran, &wide_config()) {
            ProbeOutcome::AlreadyRan(response) => {
                assert_eq!(response.results.len(), 2);
                assert_eq!(response.coverage.len(), 1);
            }
            other => panic!(
                "an absent collected_test_ids means the suite was already run, got {other:?}"
            ),
        }
    }

    /// The pool's existing sizing rules apply to a fallback exactly as they do to a
    /// selection: a suite too small (or too concentrated in one file) to earn a
    /// split keeps the single-worker path, and does not pay for extra interpreters
    /// it cannot use.
    #[test]
    fn a_suite_too_small_to_split_stays_sequential() {
        let tiny = ids(&[("a.py", 3), ("b.py", 3)]);
        assert!(matches!(
            classify_probe(probe(Some(tiny), None), &wide_config()),
            ProbeOutcome::Sequential
        ));

        let one_file = ids(&[("a.py", 500)]);
        assert!(
            matches!(
                classify_probe(probe(Some(one_file.clone()), None), &wide_config()),
                ProbeOutcome::Partition(_)
            ),
            "500 distinct test functions in one file spread across workers under the default \
             function-granularity split -- the whole point of the granularity change"
        );
        let file_atomic = PoolConfig {
            file_atomic_split: true,
            ..wide_config()
        };
        assert!(
            matches!(
                classify_probe(probe(Some(one_file), None), &file_atomic),
                ProbeOutcome::Sequential
            ),
            "under NITRO_SPLIT=file a file is never split, so a single-file suite has nowhere to spread to"
        );

        assert!(matches!(
            classify_probe(probe(Some(vec![]), None), &wide_config()),
            ProbeOutcome::Sequential
        ));
    }

    /// The two answers a probe-derived fallback is not allowed to give, and why
    /// each is a contradiction rather than merely a bad result: the probe collected
    /// these exact IDs from a live pytest session seconds earlier, so they cannot
    /// have been "confirmed deleted", and a dispatch of N > 0 tests cannot complete
    /// normally having produced no verdict for any of them.
    ///
    /// Both are cheap to detect and ruinous to believe: `missing_test_ids` is a
    /// prune instruction the daemon obeys, and an errorless empty run also advances
    /// the file-hash baseline as if the edit had been tested.
    #[test]
    fn a_probe_derived_run_reporting_stale_ids_or_no_results_is_a_contradiction() {
        let dispatched = ids(&[("a.py", 3), ("b.py", 3)]);

        let mut all_stale = probe(None, None);
        all_stale.missing_test_ids = dispatched.clone();
        assert!(
            probe_run_contradicts_the_probe(&all_stale, &dispatched),
            "IDs collected moments ago cannot have been confirmed gone"
        );

        let mut one_stale = probe(None, None);
        one_stale.results = vec![result("a.py::test_0", true)];
        one_stale.missing_test_ids = vec!["b.py::test_0".to_string()];
        assert!(
            probe_run_contradicts_the_probe(&one_stale, &dispatched),
            "a single impossible stale ID is enough -- it is still a prune instruction, and a partial \
             version of the same wrong answer"
        );

        let empty = probe(None, None);
        assert!(
            probe_run_contradicts_the_probe(&empty, &dispatched),
            "six tests dispatched, no error, and no verdict for any of them is not a real run"
        );
    }

    /// It must not fire on any answer a real run can legitimately give, or a pooled
    /// fallback would re-run the whole suite sequentially every time and silently
    /// erase its own speedup.
    #[test]
    fn an_ordinary_probe_derived_run_is_not_a_contradiction() {
        let dispatched = ids(&[("a.py", 3), ("b.py", 3)]);

        let mut ordinary = probe(None, None);
        ordinary.results = dispatched.iter().map(|id| result(id, true)).collect();
        assert!(!probe_run_contradicts_the_probe(&ordinary, &dispatched));

        let mut with_failures = probe(None, None);
        with_failures.results = dispatched
            .iter()
            .enumerate()
            .map(|(i, id)| result(id, i % 2 == 0))
            .collect();
        assert!(
            !probe_run_contradicts_the_probe(&with_failures, &dispatched),
            "failing tests are a normal outcome, not a contradiction"
        );

        // A genuine pytest-level error with no results: the run says plainly that it
        // could not complete, which is honest rather than contradictory, and the
        // daemon's existing error path already declines to record anything.
        let mut errored = probe(None, Some("pytest exited with code 4"));
        errored.results = vec![];
        assert!(!probe_run_contradicts_the_probe(&errored, &dispatched));

        // Nothing was dispatched, so there is nothing to contradict.
        assert!(!probe_run_contradicts_the_probe(&probe(None, None), &[]));
    }

    #[test]
    fn merging_keeps_every_result_and_every_coverage_entry() {
        let a = WorkerResponse {
            results: vec![result("a.py::test_0", true), result("a.py::test_1", false)],
            coverage: HashMap::from([
                (
                    "a.py::test_0".to_string(),
                    HashMap::from([("a.py".to_string(), vec![1u32])]),
                ),
                (
                    "a.py::test_1".to_string(),
                    HashMap::from([
                        ("a.py".to_string(), vec![2u32]),
                        ("shared.py".to_string(), vec![7u32]),
                    ]),
                ),
            ]),
            import_coverage: HashMap::new(),
            error: None,
            missing_test_ids: vec![],
            collected_test_ids: None,
        };
        let b = WorkerResponse {
            results: vec![result("b.py::test_0", true)],
            coverage: HashMap::from([(
                "b.py::test_0".to_string(),
                HashMap::from([
                    ("b.py".to_string(), vec![3u32]),
                    ("shared.py".to_string(), vec![7u32]),
                ]),
            )]),
            import_coverage: HashMap::new(),
            error: None,
            missing_test_ids: vec![],
            collected_test_ids: None,
        };

        let merged = merge_responses(vec![a, b]);
        assert_eq!(merged.results.len(), 3);
        assert_eq!(merged.coverage.len(), 3);
        assert_eq!(merged.error, None);
        assert_eq!(
            merged.coverage["a.py::test_1"],
            HashMap::from([
                ("a.py".to_string(), vec![2u32]),
                ("shared.py".to_string(), vec![7u32]),
            ])
        );
        assert_eq!(
            merged.coverage["b.py::test_0"],
            HashMap::from([
                ("b.py".to_string(), vec![3u32]),
                ("shared.py".to_string(), vec![7u32]),
            ])
        );
        assert_eq!(merged.results.iter().filter(|r| r.passed).count(), 2);
        assert_eq!(merged.results.iter().filter(|r| !r.passed).count(), 1);
    }

    #[test]
    fn one_failed_partition_fails_the_whole_merged_run() {
        let ok = WorkerResponse {
            results: vec![result("a.py::test_0", true)],
            coverage: HashMap::from([(
                "a.py::test_0".to_string(),
                HashMap::from([("a.py".to_string(), vec![1u32])]),
            )]),
            import_coverage: HashMap::new(),
            error: None,
            missing_test_ids: vec![],
            collected_test_ids: None,
        };
        let broken = WorkerResponse {
            results: vec![],
            coverage: HashMap::new(),
            import_coverage: HashMap::new(),
            error: Some("pytest exited with code 4".to_string()),
            missing_test_ids: vec![],
            collected_test_ids: None,
        };

        let merged = merge_responses(vec![ok, broken]);
        assert!(
            merged.error.is_some(),
            "a partition that could not complete must fail the whole run -- one worker running this batch \
             sequentially would have failed the whole invocation"
        );
    }

    #[test]
    fn missing_test_ids_are_unioned_deduplicated_and_sorted() {
        let a = WorkerResponse {
            results: vec![],
            coverage: HashMap::new(),
            import_coverage: HashMap::new(),
            error: None,
            missing_test_ids: vec!["b.py::gone".to_string(), "a.py::gone".to_string()],
            collected_test_ids: None,
        };
        let b = WorkerResponse {
            results: vec![],
            coverage: HashMap::new(),
            import_coverage: HashMap::new(),
            error: Some("something else broke".to_string()),
            missing_test_ids: vec!["a.py::gone".to_string(), "c.py::gone".to_string()],
            collected_test_ids: None,
        };

        let merged = merge_responses(vec![a, b]);
        assert_eq!(
            merged.missing_test_ids,
            vec![
                "a.py::gone".to_string(),
                "b.py::gone".to_string(),
                "c.py::gone".to_string()
            ]
        );
        assert!(
            merged.error.is_some(),
            "confirmed-stale IDs survive alongside an error -- each was established by its own isolated check"
        );
    }
}
