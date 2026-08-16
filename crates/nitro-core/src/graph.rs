// Dependency graph mapping test IDs <-> the files they cover, and the
// impacted-test selection logic that decides what to run for a given set of
// changed files.
//
// SAFETY INVARIANT: this module must never under-select. If the graph cannot
// establish confident coverage for every changed file (the file is unknown to
// it, or the graph has no data at all), it must fall back to selecting every
// known test rather than guessing, and must report that it did so via
// `SelectionResult::fallback_reason` so callers never mistake a fallback run
// for a normal selective one.
//
// The same invariant governs the result cache in this module (`pass_fingerprints`,
// `has_cached_pass`): it may only ever suppress the execution of a test that has
// already been observed to PASS with every one of its known dependency files holding
// byte-identical content. Absence of evidence -- no recorded pass, no coverage, a
// dependency whose current content is unknown -- always resolves to running the test.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap, HashSet};

/// The inverse of `file_to_tests`: test ID -> every file the graph currently records
/// coverage for that test against.
///
/// Derived on demand from `file_to_tests` (see `DependencyGraph::dependency_index`)
/// rather than stored as a second index, so the two can never drift apart. Drift
/// would be dangerous in one specific direction: a stored inverse index that had
/// fewer files than `file_to_tests` really has would let the result cache decide a
/// test's dependencies are unchanged while ignoring a file that actually changed.
/// Deriving it makes that structurally impossible -- there is only ever one record
/// of what a test depends on.
///
/// A `BTreeSet` rather than a `HashSet` because the fingerprint below is computed by
/// walking it in order, and the order has to be deterministic across processes.
pub type DependencyIndex = HashMap<String, BTreeSet<String>>;

/// How many distinct passing fingerprints are remembered per test.
///
/// More than one is required, not a nicety: an agent that edits a file and reverts it
/// produces at least two distinct contents for the same test, and the whole point of
/// this cache is to recognise the *return* to a state that already passed. A single
/// "last pass" slot would be overwritten by the intermediate run and could never hit.
///
/// Bounded because each entry is persisted in `.nitro/graph.json` and an agent session
/// can produce unboundedly many distinct file contents. Evicting the oldest entry can
/// only ever cause a test to be run again when it need not have been -- the safe
/// direction, and the same bias as everything else in this crate.
const MAX_PASS_FINGERPRINTS_PER_TEST: usize = 8;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct DependencyGraph {
    /// file path -> set of test IDs known to cover it
    file_to_tests: HashMap<String, HashSet<String>>,
    /// every test ID the graph has ever recorded, regardless of coverage --
    /// this is the "run everything known" fallback set.
    all_tests: HashSet<String>,
    /// every file the graph has ever seen coverage for -- a changed file NOT in
    /// this set is what triggers the safety-invariant fallback.
    known_files: HashSet<String>,
    /// file path -> content hash as of the end of nitro's own last completed run.
    ///
    /// This is nitro's answer to "changed since I last ran", which is the question
    /// a plain `nitro run` (no `--base-ref`) needs and which git cannot answer --
    /// see the module comment on `crate::diff`. It is deliberately SEPARATE from
    /// `known_files`: `known_files` means "coverage has been recorded for this
    /// file", while this map means "this is what the file looked like last time",
    /// and a file can legitimately be in one and not the other. Nothing in
    /// `impacted_tests` reads this map; it only ever feeds the computation of the
    /// changed-files list handed TO `impacted_tests`, so the safety invariant's
    /// unknown-file fallback is untouched by it.
    ///
    /// `#[serde(default)]` so a `.nitro/graph.json` written before this field
    /// existed still loads. Such a graph comes back with an empty map, which makes
    /// every file read as changed on the next run -- one over-selecting fallback
    /// run, then it settles. Over-selecting once on upgrade is the correct
    /// direction to fail.
    #[serde(default)]
    file_hashes: HashMap<String, String>,
    /// test ID -> fingerprints of that test's complete dependency set, one per
    /// distinct state in which the test has actually been executed and PASSED.
    /// Most recent last; capped at `MAX_PASS_FINGERPRINTS_PER_TEST`.
    ///
    /// This is the result cache: a selected test whose dependencies currently
    /// fingerprint to one of these values has already been observed to pass on
    /// exactly this content, so re-executing it can only produce the same answer.
    ///
    /// Three properties make that safe, and all three are load-bearing:
    ///
    /// - PASSES ONLY. A failure never lands here, and `record_non_pass` wipes a
    ///   test's whole list the moment it does anything other than pass, so a
    ///   non-empty list means "every execution of this test since its last
    ///   non-pass passed". Nothing here can ever suppress a run of a test whose
    ///   last outcome was a failure, a skip, or unknown -- those all run for real.
    /// - COMPLETE DEPENDENCY SET OR NOTHING. A fingerprint covers every file the
    ///   graph records coverage for on that test (see `fingerprint`), so a change
    ///   to any one of them yields a different fingerprint and a miss. If the
    ///   dependency set cannot be fully established -- no recorded coverage at all,
    ///   or a dependency missing from the current scan -- no fingerprint can be
    ///   computed and the test runs.
    /// - NEVER CONSULTED FOR A FALLBACK SELECTION. That gate lives in the caller
    ///   (`nitrod`'s `handle_run_with_timeout`), because the fallback exists
    ///   precisely for the case where coverage confidence is absent, and a cache
    ///   built on coverage data has nothing trustworthy to say there.
    ///
    /// `#[serde(default)]` so a `.nitro/graph.json` written before this field
    /// existed still loads -- it comes back empty, which just means no test is
    /// cache-eligible until it next runs and passes.
    #[serde(default)]
    pass_fingerprints: HashMap<String, Vec<String>>,
    /// file path -> test ID -> the hashes of the regions of that file the test
    /// actually depends on, as of the last run in which the test executed.
    ///
    /// This is what turns "this file changed" into "this file changed in a way
    /// this test can see". `file_to_tests` alone can only answer the first, which
    /// is why a comment appended to a 6000-line module used to re-run every test
    /// that had ever touched it. The hashes themselves are opaque here on purpose:
    /// `crate::pyblocks` decides what a region is and how it is hashed, and this
    /// module only ever asks whether a recorded hash is still among the ones the
    /// file currently offers.
    ///
    /// Three properties keep this from ever under-selecting:
    ///
    /// - ABSENCE MEANS SELECT. No entry for a (file, test) pair -- a
    ///   non-Python file, a file whose structure could not be scanned
    ///   confidently, a graph written before this field existed, a test whose
    ///   coverage was recorded by a `--base-ref` run -- resolves to the old
    ///   behavior: the test is selected whenever the file changes.
    /// - REPLACED, NEVER ACCUMULATED. Recording overwrites a (file, test) entry
    ///   rather than merging into it, because the hashes describe one specific
    ///   content and merging in an older content's hashes would leave hashes that
    ///   can never be satisfied again. That would be safe (the test would simply
    ///   always be selected) but it would silently undo this whole feature.
    /// - EMPTY MEANS SELECT. An entry recorded as an empty list is treated
    ///   exactly like a missing one, so no arrangement of empty data can ever
    ///   satisfy the subset check vacuously.
    ///
    /// `#[serde(default)]` so a `.nitro/graph.json` written before this field
    /// existed still loads; it comes back empty, which is the pre-feature
    /// behavior, and refills as tests run.
    #[serde(default)]
    file_test_regions: HashMap<String, HashMap<String, Vec<String>>>,
    /// file path -> the regions of that file that ran at IMPORT time, as of the
    /// last run that measured it. Every test covering the file depends on all of
    /// them, so this is stored once per file rather than repeated per test.
    ///
    /// Import-time code -- a function called by a module-level assignment, by a
    /// class body, or by a decorator -- belongs to no test by construction: it runs
    /// before any test's coverage context is open. So per-test regions alone can
    /// never account for it, and without this a change to such a function selected
    /// nothing at all.
    ///
    /// EMPTY (but present) means "this file was measured and has no
    /// import-executed definitions" -- the ordinary case, and vacuously
    /// satisfied. ABSENT means "this file has never been measured at all",
    /// which is NOT the same claim and is NOT satisfied: it resolves toward
    /// running every test that covers the file, same as any other unmeasured
    /// dependency (see `record_import_regions`'s doc for why `None` must
    /// never overwrite a present entry with absence). The field rename above
    /// (from `file_test_blocks`) is what stops a `graph.json` written before
    /// this existed from pairing stale per-test regions with a missing
    /// import map -- such a graph now loads with no region data at all and
    /// over-selects once.
    #[serde(default)]
    file_import_regions: HashMap<String, Vec<String>>,
    /// file path -> the file's PREAMBLE hash as of the last run that measured
    /// its import behavior. Companion to `file_import_regions`, for one
    /// specific consumer: the import-only-file gate in
    /// `impacted_tests_with_regions`'s unknown-file check.
    ///
    /// `file_import_regions` deliberately excludes preamble-carried lines
    /// (module-level statements) because every PER-TEST dependency set
    /// already contains the preamble hash -- but an import-only file has no
    /// per-test records at all, so for it the regions alone say nothing
    /// about module-level edits. Without this hash, "stored import regions
    /// all still present" would read a version-bump in a re-export
    /// `__init__.py` as invisible -- silent under-selection. With it, the
    /// gate demands the preamble hash still be among the file's current
    /// hashes too, so any module-level change (a new export, a new
    /// statement) breaks the match and falls back.
    ///
    /// ABSENT means the same thing absence means one field up: never
    /// measured under this scheme, trust nothing, fall back. A graph.json
    /// written before this field existed loads with it empty and behaves
    /// exactly as before until the next completed run records it.
    #[serde(default)]
    file_import_preambles: HashMap<String, String>,
    /// Test IDs whose LAST real execution failed and that have not passed
    /// since. Every selection includes them until they pass again -- the
    /// testmon contract, and a correctness requirement, not a convenience:
    /// without it a failure is reported exactly once and then silently
    /// vanishes from every later run whose diff doesn't happen to touch it
    /// (found by the 10-repo soak as a real false negative against the
    /// release gate: full suite failing, nitro selecting 0). Persisted, so a
    /// daemon restart cannot forget a known failure either.
    #[serde(default)]
    failing_tests: HashSet<String>,
    /// Test IDs whose failure has actually been SHOWN to a client and that
    /// the client has not since been shown passing or told were resolved.
    /// Distinct from `failing_tests` on purpose: the daemon learns verdicts
    /// from background work too (speculative pre-runs, idle verification),
    /// so `failing_tests` tracks what the DAEMON knows while this tracks
    /// what the CLIENT has been told -- and the difference between them is
    /// exactly the bookkeeping two real trust bugs came down to. A failure
    /// shown once and then cleared by a background run must be ANNOUNCED as
    /// resolved on the next client response, never silently dropped to
    /// "0 selected, 0 failed" (the blind-eval false green); and a failure
    /// the daemon discovered in the background but never showed anyone must
    /// be labeled NEW when the client finally sees it, not "(already failing
    /// before this change)" (the same eval's mislabeled regression).
    /// Selection never reads this set -- re-running until pass keys off
    /// `failing_tests` alone. Persisted, so a daemon restart cannot forget
    /// what a client was shown either.
    #[serde(default)]
    reported_failing: HashSet<String>,
    /// The most recent BACKGROUND run (speculative pre-run or idle
    /// verification) completed since the last client contact, if any.
    /// Recorded by those paths, cleared one-shot at the client boundary.
    /// Exists to answer the second blind-eval trust finding: a bare
    /// `nitro run`/`nitro impact` measures change since nitro LAST REACTED
    /// to the tree, and a background run reacts -- so "0 file(s) changed"
    /// right after a real edit is correct but reads as broken unless the
    /// response can say "a background run already covered that edit".
    /// Persisted so the read-only `nitro impact` (a separate process that
    /// only ever loads graph.json) can print it too.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_background_run: Option<crate::protocol::BackgroundRunNote>,
    /// Set when the last real pytest invocation could not complete -- most
    /// importantly a COLLECTION failure (a test file that no longer imports),
    /// which produces no test items, no verdicts, and therefore nothing the
    /// failing-test set could remember. While this is set, no run may skip
    /// invoking pytest: a 0-selected diff would otherwise report "0 failed"
    /// on a tree where plain pytest aborts outright -- an agent ships broken
    /// code on nitro's word (found by the OSS soak: a test file with a
    /// missing import was invisible to every later 0-selected run). Cleared
    /// by the next invocation that completes without a worker error.
    #[serde(default)]
    last_run_broken: Option<String>,
    /// False until this project has completed one real pytest invocation.
    /// A first-ever `nitro run` whose diff happens to be empty (a fresh
    /// clone at a merge commit, a brand-new project) must not answer
    /// "0 selected, 0 failed" from a graph that has never observed anything
    /// -- the OSS soak produced exactly that: an env-broken suite reported
    /// green because nitro had no baseline and no diff. Until this is true,
    /// an empty selection forces the discovery fallback; one completed run
    /// (even one that collects zero tests) establishes the baseline.
    #[serde(default)]
    baseline_established: bool,
    /// How many `nitro run --all` invocations have completed on this project
    /// with every failure already known to the graph beforehand. Each such run
    /// is direct evidence that selection has not silently skipped a breaking
    /// test: the full suite agreed with everything the selective runs claimed.
    /// This is the trust ledger an agent (or a skeptical human) reads to decide
    /// how much weight nitro's selective verdicts deserve. A full run that
    /// surfaces a NEW failure does not increment it -- see the daemon's
    /// `--all` handling for how that case is reported instead.
    #[serde(default)]
    verified_full_runs: u64,
    /// test ID -> wall-clock milliseconds of that test's most recent real
    /// execution. Pure scheduling metadata: the pool's partitioner weighs
    /// files by these instead of by test COUNT, so one 8-second integration
    /// test no longer counts the same as eighty microtests when balancing
    /// workers or printing CI shards. Deliberately outside every correctness
    /// path -- nothing that decides WHICH tests run reads this map, so a
    /// stale or missing duration can only ever mis-balance a partition,
    /// never mis-select. Last observation wins (no averaging): an agent's
    /// edit can legitimately change a test's cost, and the most recent run
    /// is the best available estimate of the next one.
    #[serde(default)]
    test_durations: HashMap<String, u64>,
    /// True when in-memory state has diverged from what `to_json` last
    /// described at load/save time. Set by every mutator that actually
    /// changes state; cleared by `mark_saved`. Lets `persist::save` skip
    /// serializing and rewriting a multi-MB graph.json after a run that
    /// changed nothing (measured 70ms per no-op invocation on click's
    /// 12.7MB graph). Never serialized: a loaded graph starts clean.
    #[serde(skip)]
    dirty: bool,
}

/// pytest's own default test-file patterns, and nothing looser: `test_*.py`
/// or `*_test.py`. Everything else -- `conftest.py`, plugin modules, source
/// files -- can influence OTHER tests and must keep the full fallback.
/// Deliberately conservative: a project that customizes `python_files` to
/// something these patterns miss just keeps the old always-fallback behavior
/// for its new test files, which costs speed, never safety.
pub fn is_test_file_path(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    let Some(stem) = name.strip_suffix(".py") else {
        return false;
    };
    name.starts_with("test_") || stem.ends_with("_test")
}

/// Fingerprint of a test's complete dependency set at a given moment: a BLAKE3
/// digest over every `(dependency path, content hash)` pair, in sorted order.
///
/// Returns `None` -- meaning "no confident answer, so the caller must run the test"
/// -- in the two cases where a fingerprint would be a lie:
///
/// - `deps` is empty. The graph has no coverage for this test, so there is nothing
///   to compare and no basis for claiming its inputs are unchanged.
/// - A dependency has no entry in `current`. It was deleted, or it lives outside the
///   scanned tree (the worker leaves paths outside the project directory absolute,
///   and the scan never produces an absolute key), so its current content is unknown.
///
/// Fields are NUL-delimited. Without a delimiter, `("ab", "cdef")` and `("a",
/// "bcdef")` would hash identically, and two different dependency states colliding
/// reads as "unchanged" -- the silent under-selection this crate exists to prevent.
/// Paths come from `git ls-files -z`, which cannot produce a NUL inside a path, and
/// the hashes are hex, so the delimiter is unambiguous.
fn fingerprint(deps: &BTreeSet<String>, current: &HashMap<String, String>) -> Option<String> {
    if deps.is_empty() {
        return None;
    }
    let mut hasher = blake3::Hasher::new();
    for dep in deps {
        let hash = current.get(dep)?;
        hasher.update(dep.as_bytes());
        hasher.update(&[0]);
        hasher.update(hash.as_bytes());
        hasher.update(&[0]);
    }
    Some(hasher.finalize().to_hex().to_string())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectionResult {
    pub test_ids: Vec<String>,
    pub fallback_reason: Option<String>,
}

impl DependencyGraph {
    pub fn new() -> Self {
        Self::default()
    }

    /// Has any state changed since the last `mark_saved` (or since load)?
    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    /// Called by persistence after a successful write (and by `from_json`
    /// semantics -- a freshly loaded graph is clean by construction, since
    /// `dirty` is `#[serde(skip)]` and defaults to false).
    pub fn mark_saved(&mut self) {
        self.dirty = false;
    }

    /// Records that `test_id` covers each file in `touched_files`. Coverage
    /// accumulates across calls -- calling this again for the same test_id
    /// adds to its known coverage rather than replacing it, so a test's
    /// history of what it has ever touched is never lost.
    pub fn record_coverage(&mut self, test_id: &str, touched_files: &[String]) {
        self.dirty = true;
        self.all_tests.insert(test_id.to_string());
        for file in touched_files {
            self.known_files.insert(file.clone());
            self.file_to_tests
                .entry(file.clone())
                .or_default()
                .insert(test_id.to_string());
        }
    }

    /// Records which regions of `file` the test `test_id` depends on, replacing
    /// whatever was recorded for that pair before (see the `file_test_regions`
    /// field comment for why replacement, not accumulation).
    ///
    /// `None` -- the file has no usable block structure, or the test's line
    /// numbers could not be resolved against it -- deliberately ERASES any
    /// previous entry rather than leaving it in place. A stale entry describing
    /// content nitro can no longer verify is precisely the shape of record that
    /// could declare a test unaffected by a change it really does see.
    ///
    /// Callers must pass regions derived from the content the test actually
    /// executed against (the pre-run scan), never from a later re-read.
    pub fn record_covered_regions(
        &mut self,
        test_id: &str,
        file: &str,
        regions: Option<Vec<String>>,
    ) {
        self.dirty = true;
        match regions {
            Some(regions) if !regions.is_empty() => {
                self.file_test_regions
                    .entry(file.to_string())
                    .or_default()
                    .insert(test_id.to_string(), regions);
            }
            _ => {
                if let Some(per_test) = self.file_test_regions.get_mut(file) {
                    per_test.remove(test_id);
                    if per_test.is_empty() {
                        self.file_test_regions.remove(file);
                    }
                }
            }
        }
    }

    /// Records which regions of `file` ran at import time, replacing whatever was
    /// recorded for it before. Applies to every test covering the file.
    ///
    /// `Some(regions)` -- including an EMPTY vec -- means this run actually measured
    /// `file`'s import-time behavior and found exactly `regions` (possibly none) of
    /// it executed. That is positive evidence and is stored as-is: an empty vec is a
    /// real "measured, nothing to see" record, distinct from having no record at
    /// all, and `import_intact`'s absence check (`graph.rs`) relies on that
    /// distinction to treat a genuinely-measured-empty file as satisfied while still
    /// treating a never-measured file as uncertain.
    ///
    /// `None` means this run did NOT measure `file` at all -- not imported this time,
    /// or its import lines could not be resolved against the scan -- and leaves any
    /// existing record untouched. Unlike `record_covered_regions`, `None` here must
    /// never erase: a selective run only measures what its own tests import, so
    /// erasing on every file it didn't touch would silently destroy the only
    /// evidence recorded for the rest of the tree, reopening the exact hole this
    /// mechanism exists to close.
    pub fn record_import_regions(&mut self, file: &str, regions: Option<Vec<String>>) {
        if let Some(regions) = regions {
            if self.file_import_regions.get(file) != Some(&regions) {
                self.dirty = true;
                self.file_import_regions.insert(file.to_string(), regions);
            }
        }
    }

    /// See the `file_import_preambles` field. Recorded from the same run that
    /// records the file's import regions -- the two are one measurement.
    pub fn record_import_preamble(&mut self, file: &str, preamble_hash: String) {
        if self.file_import_preambles.get(file) != Some(&preamble_hash) {
            self.dirty = true;
            self.file_import_preambles
                .insert(file.to_string(), preamble_hash);
        }
    }

    /// True when `file` has a recorded import record -- regions AND preamble
    /// -- i.e. imports have been measured executing it. Such a file is NOT
    /// invisible to the suite even if no per-test coverage names it: every
    /// test runs its import-time code. Read by `nitro impact`'s test-gap
    /// signal so a pure re-export `__init__.py` stops being reported as
    /// "NO TEST COVERS this".
    pub fn has_import_record(&self, file: &str) -> bool {
        self.file_import_regions.contains_key(file) && self.file_import_preambles.contains_key(file)
    }

    /// The import-only-file gate for the unknown-file fallback: `file` has
    /// never earned per-test coverage (it executes only at import), but its
    /// entire import-visible surface -- every recorded import region AND the
    /// preamble that carries its module-level statements -- is still present
    /// byte-for-byte among the file's current hashes. Under exactly that
    /// evidence, the change is invisible to every test (a comment, a
    /// docstring, formatting), and running 1000 tests for it protects
    /// nothing.
    ///
    /// Everything else refuses: no scan blocks for the file (non-Python
    /// files like `.pyi` stubs -- their consumers read them as DATA, which no
    /// trace can see), no recorded regions, no recorded preamble (a graph
    /// from before this field existed), or any hash missing (a real
    /// import-visible edit). Refusal falls back to running everything, the
    /// same direction every other uncertainty here resolves.
    fn import_surface_unchanged(
        &self,
        file: &str,
        available: Option<&HashMap<String, HashSet<String>>>,
    ) -> bool {
        let Some(present) = available.and_then(|a| a.get(file)) else {
            return false;
        };
        let Some(regions) = self.file_import_regions.get(file) else {
            return false;
        };
        let Some(preamble) = self.file_import_preambles.get(file) else {
            return false;
        };
        present.contains(preamble) && regions.iter().all(|r| present.contains(r))
    }

    pub fn known_files(&self) -> HashSet<String> {
        self.known_files.clone()
    }

    /// How many tests this graph has ever recorded coverage for. Reporting
    /// only ("12 of 1189 tests impacted") -- selection never reads a count.
    /// Every known test id, unordered. Read-only view for callers that mine
    /// the id set itself (e.g. `--draft-test` reading the repo's test
    /// placement conventions off it) rather than selecting from it.
    pub fn all_test_ids(&self) -> impl Iterator<Item = &String> {
        self.all_tests.iter()
    }

    pub fn test_count(&self) -> usize {
        self.all_tests.len()
    }

    /// The per-file content hashes recorded at the end of nitro's last completed
    /// run. Empty on a fresh graph, which correctly makes every file read as
    /// changed the first time (see `crate::diff::changed_files_since_hashes`).
    pub fn file_hashes(&self) -> &HashMap<String, String> {
        &self.file_hashes
    }

    /// Replaces the recorded per-file hashes wholesale with a fresh working-tree
    /// scan. Replacement, not a merge: a file that has disappeared from the scan
    /// must lose its recorded hash too, otherwise a deleted file would be reported
    /// as changed on every subsequent run forever -- the same never-resetting
    /// growth this mechanism replaces.
    ///
    /// Callers must only call this after a run has actually completed, never
    /// before or during one. Recording a file's hash is nitro asserting "I have
    /// already reacted to this file's current contents"; doing that for a run that
    /// then failed, timed out, or never happened would mean the next run no longer
    /// sees the file as changed and silently skips the tests that change should
    /// have triggered.
    pub fn record_file_hashes(&mut self, hashes: HashMap<String, String>) {
        // The one mutator that runs on EVERY invocation including no-ops, so
        // it compares before dirtying: an unchanged tree must leave a clean
        // graph clean, or no-op runs pay the full rewrite forever.
        if self.file_hashes == hashes {
            return;
        }
        self.dirty = true;
        self.file_hashes = hashes;
    }

    /// The inverse of `file_to_tests`, built fresh from it. Build this ONCE per run
    /// and hand it to `has_cached_pass`/`record_pass`: building it is O(total
    /// coverage edges), which is cheap once and wasteful per test.
    ///
    /// Build it AFTER recording a run's coverage, never before, so a test that has
    /// just gained a new dependency is fingerprinted against its real, current
    /// dependency set rather than a stale smaller one.
    pub fn dependency_index(&self) -> DependencyIndex {
        let mut index: DependencyIndex = HashMap::new();
        for (file, tests) in &self.file_to_tests {
            for test in tests {
                index.entry(test.clone()).or_default().insert(file.clone());
            }
        }
        index
    }

    /// True when this test has already been executed, and passed, with every one of
    /// its dependency files holding exactly the content they hold now -- so running
    /// it again cannot produce a different result and it may be reported from cache
    /// instead of executed.
    ///
    /// False whenever that cannot be established with confidence: no recorded pass,
    /// no recorded coverage, a dependency whose current content is unknown, a
    /// dependency set that has changed shape since the pass was recorded, or any
    /// content difference at all. Callers must run the test in every one of those
    /// cases.
    ///
    /// Callers must additionally never consult this for a test selected by the
    /// safety-invariant fallback -- see the `pass_fingerprints` field comment.
    pub fn has_cached_pass(
        &self,
        test_id: &str,
        index: &DependencyIndex,
        current: &HashMap<String, String>,
    ) -> bool {
        let Some(recorded) = self.pass_fingerprints.get(test_id) else {
            return false;
        };
        let Some(deps) = index.get(test_id) else {
            return false; // no coverage recorded for this test at all
        };
        let Some(current_fingerprint) = fingerprint(deps, current) else {
            return false; // dependency set incomplete or unfingerprintable
        };
        recorded.contains(&current_fingerprint)
    }

    /// Records that `test_id` really executed and passed with its dependencies in
    /// the state described by `current`.
    ///
    /// `current` must be the hashes of the tree as it was when the run STARTED (the
    /// same pre-run scan `record_file_hashes` is given), because that is the content
    /// the test actually ran against. Fingerprinting a post-run rescan would record a
    /// pass for content the test never saw.
    ///
    /// Callers must only call this for a test that genuinely executed to a pass in a
    /// run that completed. A test that failed, was skipped, or never ran must go to
    /// `record_non_pass` instead: a skip is not evidence the test passes on this
    /// content, it is evidence the test did not run.
    pub fn record_pass(
        &mut self,
        test_id: &str,
        index: &DependencyIndex,
        current: &HashMap<String, String>,
    ) {
        let Some(deps) = index.get(test_id) else {
            return;
        };
        let Some(new_fingerprint) = fingerprint(deps, current) else {
            return;
        };
        self.dirty = true;
        let entry = self
            .pass_fingerprints
            .entry(test_id.to_string())
            .or_default();
        // Re-recording an identical fingerprint must move it to the most-recent end
        // rather than duplicate it, or a test re-running on unchanged content (which
        // happens whenever a *different* dependency of a shared file changes) would
        // fill the whole bounded list with one repeated value and evict every other
        // state the test is known to pass in.
        entry.retain(|f| *f != new_fingerprint);
        entry.push(new_fingerprint);
        if entry.len() > MAX_PASS_FINGERPRINTS_PER_TEST {
            let excess = entry.len() - MAX_PASS_FINGERPRINTS_PER_TEST;
            entry.drain(0..excess);
        }
    }

    /// Forgets every cached pass for `test_id`. Called whenever a real execution of
    /// the test ends in anything other than a pass -- a failure, a skip, an error.
    ///
    /// Wiping the whole list rather than just the fingerprint that failed is the
    /// deliberate, conservative reading of "a cache-skip only ever applies to a test
    /// whose last recorded outcome was PASS": after this, the test's cache is empty,
    /// so it runs for real on every content -- including contents it has passed on
    /// before -- until it passes again. That costs one real run and removes any
    /// possibility of a cache entry outliving a failure.
    pub fn record_non_pass(&mut self, test_id: &str) {
        if self.pass_fingerprints.remove(test_id).is_some() {
            self.dirty = true;
        }
    }

    /// `record_non_pass`, but the argument may be a PATH-shaped dispatch
    /// target rather than a node ID. A targeted `nitro run tests/test_a.py`
    /// dispatches the string the agent typed, and if that run is lost (a
    /// pooled sibling died, a timeout), the eviction path must wipe the
    /// cached passes of everything the target could have executed -- and an
    /// exact-key remove of `"tests/test_a.py"` matches no cached
    /// `"tests/test_a.py::test_x"` entry at all, silently keeping a pass
    /// fingerprint for a test that may just have been watched failing. So a
    /// target wipes itself, everything under it as a file (`target::...`),
    /// and everything under it as a directory (`target/...`). Over-wiping is
    /// the safe direction: a wiped pass only costs one re-execution.
    pub fn record_non_pass_matching(&mut self, target: &str) {
        self.record_non_pass(target);
        let file_prefix = format!("{}::", target.trim_end_matches('/'));
        let dir_prefix = format!("{}/", target.trim_end_matches('/'));
        let under_target: Vec<String> = self
            .pass_fingerprints
            .keys()
            .filter(|k| k.starts_with(&file_prefix) || k.starts_with(&dir_prefix))
            .cloned()
            .collect();
        for key in under_target {
            self.record_non_pass(&key);
        }
    }

    /// A real execution verdict for `test_id`: failed -> it joins every
    /// future selection until it passes; passed -> it leaves that set. Only
    /// callers holding an actual executed result may call this -- a cached
    /// pass is already barred from failing tests (`has_cached_pass` is never
    /// consulted for them), and a skipped test carries no verdict.
    pub fn record_verdict(&mut self, test_id: &str, passed: bool) {
        let changed = if passed {
            self.failing_tests.remove(test_id)
        } else {
            self.failing_tests.insert(test_id.to_string())
        };
        if changed {
            self.dirty = true;
        }
    }

    /// See the `last_run_broken` field: while `Some`, callers must not skip
    /// invoking pytest, however empty the selection.
    pub fn last_run_broken(&self) -> Option<&str> {
        self.last_run_broken.as_deref()
    }

    pub fn record_run_broken(&mut self, reason: &str) {
        if self.last_run_broken.as_deref() != Some(reason) {
            self.last_run_broken = Some(reason.to_string());
            self.dirty = true;
        }
    }

    pub fn record_run_completed(&mut self) {
        if self.last_run_broken.is_some() {
            self.last_run_broken = None;
            self.dirty = true;
        }
        if !self.baseline_established {
            self.baseline_established = true;
            self.dirty = true;
        }
    }

    /// See the `baseline_established` field.
    pub fn baseline_established(&self) -> bool {
        self.baseline_established
    }

    /// See the `test_durations` field: last observed execution time, for
    /// partition balancing only.
    pub fn record_duration(&mut self, test_id: &str, duration_ms: u64) {
        // Only mark dirty on real change: durations are recorded for every
        // executed test on every run, and a run that reproduced yesterday's
        // timings to the millisecond should not force a multi-MB graph.json
        // rewrite by itself.
        if self.test_durations.get(test_id) != Some(&duration_ms) {
            self.test_durations.insert(test_id.to_string(), duration_ms);
            self.dirty = true;
        }
    }

    /// See the `test_durations` field.
    pub fn test_durations(&self) -> &HashMap<String, u64> {
        &self.test_durations
    }

    /// See the `verified_full_runs` field. Returns the new count.
    pub fn record_verified_full_run(&mut self) -> u64 {
        self.dirty = true;
        self.verified_full_runs += 1;
        self.verified_full_runs
    }

    /// See the `verified_full_runs` field.
    pub fn verified_full_runs(&self) -> u64 {
        self.verified_full_runs
    }

    /// The still-failing set, filtered to tests that still exist. `pub` for one
    /// read-only consumer: failure attribution (`nitrod::run`), which needs
    /// "was this test already failing BEFORE this run" -- everything else
    /// reaches this set only through selection.
    pub fn known_failing(&self) -> impl Iterator<Item = &String> {
        self.failing_tests
            .iter()
            .filter(|t| self.all_tests.contains(*t))
    }

    /// See the `reported_failing` field: has this test's failure been shown
    /// to a client and not since been shown/announced resolved? The one
    /// consumer outside this module is failure attribution (`nitrod::run`),
    /// whose "(already failing before this change)" label must mean "YOU
    /// were already told about this", not "the daemon already knew".
    pub fn reported_failing_contains(&self, test_id: &str) -> bool {
        self.reported_failing.contains(test_id)
    }

    /// The client-boundary update for `reported_failing`, called once per
    /// response that actually reaches a client. `shown` is exactly what that
    /// response tells the client, id by id: executed and cached verdicts,
    /// with failures marked false.
    ///
    /// Returns the ids to ANNOUNCE as resolved in the background: previously
    /// reported as failing, not failing now, and not part of this response's
    /// own results (a test this response re-ran and showed passing needs no
    /// second announcement). The set itself then updates from the response's
    /// own contents -- never a wholesale sync to `failing_tests`, because a
    /// targeted run's response says nothing about tests outside its targets,
    /// and marking a background-discovered failure "shown" without it ever
    /// appearing in a response would recreate the mislabel this exists to
    /// fix.
    pub fn reconcile_reported_failures(&mut self, shown: &HashMap<String, bool>) -> Vec<String> {
        let mut resolved: Vec<String> = self
            .reported_failing
            .iter()
            .filter(|id| !self.failing_tests.contains(*id) && !shown.contains_key(*id))
            .cloned()
            .collect();
        resolved.sort();
        let mut updated = self.reported_failing.clone();
        for id in &resolved {
            updated.remove(id);
        }
        for (id, passed) in shown {
            if *passed {
                updated.remove(id);
            } else {
                updated.insert(id.clone());
            }
        }
        if updated != self.reported_failing {
            self.reported_failing = updated;
            self.dirty = true;
        }
        resolved
    }

    /// See the `last_background_run` field. Recording is last-writer-wins:
    /// the note answers "what has nitro already reacted to since you last
    /// asked", and the newest background run is that answer.
    pub fn record_background_run(&mut self, note: crate::protocol::BackgroundRunNote) {
        if self.last_background_run.as_ref() != Some(&note) {
            self.last_background_run = Some(note);
            self.dirty = true;
        }
    }

    /// See the `last_background_run` field.
    pub fn last_background_run(&self) -> Option<&crate::protocol::BackgroundRunNote> {
        self.last_background_run.as_ref()
    }

    /// One-shot consumption at the client boundary: once a client response
    /// has had the chance to carry the note, the next background run starts
    /// a fresh story.
    pub fn clear_background_run(&mut self) {
        if self.last_background_run.is_some() {
            self.last_background_run = None;
            self.dirty = true;
        }
    }

    /// Selects tests impacted by `changed_files`. If every changed file is one the
    /// graph has coverage data for, only the tests covering those files are
    /// selected. If ANY changed file is unknown to the graph -- or the graph has no
    /// data at all -- the safety invariant fires: every known test is selected
    /// instead, and `fallback_reason` explains why. This function must never return
    /// a selection that's a strict subset of what's actually needed; when in doubt
    /// it must over-select, never under-select.
    pub fn impacted_tests(&self, changed_files: &[String]) -> SelectionResult {
        self.impacted_tests_with_regions(changed_files, None)
    }

    /// `impacted_tests`, refined by what each changed file currently contains.
    ///
    /// `available` maps a changed file to the complete set of region hashes its
    /// CURRENT content offers (`pyblocks::FileBlocks::available_hashes`). A test
    /// covering that file is skipped only when every region it was recorded as
    /// depending on is still among them -- i.e. when the file changed somewhere
    /// this test cannot reach. Comparison is by content identity, never by
    /// position, so a region that merely moved still counts as present.
    ///
    /// Everything about this narrowing fails toward selecting:
    ///
    /// - The unknown-file fallback is evaluated FIRST and is untouched. A changed
    ///   file the graph has no coverage for still runs every known test, which is
    ///   the case that keeps `__init__.py`-style collection-time-only files safe.
    /// - `None` for `available`, or no entry for a file, means "no information",
    ///   and the file selects every test covering it exactly as before. The
    ///   `--base-ref` path passes `None` and is therefore bit-for-bit unchanged.
    /// - No recorded regions for a (file, test) pair means the same thing.
    ///
    /// So the only way a test is dropped from the selection is on positive
    /// evidence, recorded from a real run, that the content it depends on is still
    /// there.
    pub fn impacted_tests_with_regions(
        &self,
        changed_files: &[String],
        available: Option<&HashMap<String, HashSet<String>>>,
    ) -> SelectionResult {
        if changed_files.is_empty() {
            // Even a no-change invocation re-selects every known-failing test:
            // a failure that has not been observed to pass yet is standing
            // business, not consumed news. Without this, a failure was
            // reported exactly once and then vanished from every later run
            // whose diff didn't touch it -- a real false negative against the
            // release gate, found by the OSS soak.
            let mut ids: Vec<String> = self.known_failing().cloned().collect();
            ids.sort();
            return SelectionResult {
                test_ids: ids,
                fallback_reason: None,
            };
        }

        // A file with no per-test coverage is not automatically a mystery:
        // an import-only file (a pure re-export `__init__.py`) earns no
        // coverage because its code runs before any test's context opens --
        // but its import record can PROVE a change is invisible (see
        // `import_surface_unchanged`). Only proven-invisible files are
        // excused from the fallback; they then contribute zero tests in the
        // loop below, exactly like a known file whose regions are intact.
        let (import_changed, never_seen): (Vec<&String>, Vec<&String>) = changed_files
            .iter()
            .filter(|f| !self.known_files.contains(*f))
            .filter(|f| !self.import_surface_unchanged(f, available))
            .partition(|f| self.has_import_record(f));
        // A NEW test file is the second unknown the graph can answer more
        // precisely than "run everything" (measured on wrapt: two of its
        // seven walk commits fell back on a brand-new tests/*.py alone). A
        // file the graph has never seen cannot have influenced any EXISTING
        // test's recorded dependencies, and pytest's own test-file patterns
        // (`test_*.py` / `*_test.py`) exclude `conftest.py` and plugins --
        // the files that CAN reach into other tests. So when every unknown
        // is a new test file, the safe-and-complete answer is: run each new
        // file in full (the path selects everything pytest collects in it),
        // alongside the normal selection for the known changed files. Any
        // other unknown in the same change set still runs everything.
        //
        // One more requirement before a new test file may run itself: its
        // directory chain must already hold tests the graph knows. Dispatch
        // is explicit-by-path, so it IGNORES the project's pytest collection
        // config -- a `test_*.py` somewhere pytest would never collect
        // (custom `testpaths`, an excluded examples/ dir, an agent's scratch
        // directory) would run here where the old full-suite fallback's
        // discovery would rightly have skipped it. If it then failed (a
        // scratch file with missing deps), it would re-run as a standing
        // failure on every later invocation, and even `nitro run --all`
        // never collects it to clear it -- a permanent red loop created by a
        // path the fallback never took. Known tests in an ancestor directory
        // are the evidence that pytest actually collects tests there; a new
        // test file anywhere else keeps the full fallback (slower, never
        // wrong).
        let known_test_dirs: HashSet<&str> = self
            .all_tests
            .iter()
            .filter_map(|id| id.split("::").next())
            .map(|file| file.rsplit_once('/').map_or("", |(dir, _)| dir))
            .collect();
        let collectable_here = |path: &str| {
            let mut dir = path.rsplit_once('/').map_or("", |(dir, _)| dir);
            loop {
                if known_test_dirs.contains(dir) {
                    return true;
                }
                match dir.rsplit_once('/') {
                    Some((parent, _)) => dir = parent,
                    None => return !dir.is_empty() && known_test_dirs.contains(""),
                }
            }
        };
        let (new_test_files, never_seen): (Vec<&String>, Vec<&String>) = never_seen
            .into_iter()
            .partition(|f| is_test_file_path(f) && collectable_here(f));
        if !import_changed.is_empty() || !never_seen.is_empty() {
            let mut ids: Vec<String> = self.all_tests.iter().cloned().collect();
            ids.sort();
            // Two different honest reasons: "never measured" and "import-time
            // code changed" both run everything, but the second is selection
            // WORKING (every test executes that file's imports), not missing
            // data -- and the old blanket "no coverage data" wording read as
            // a bug report to a real user.
            let mut parts: Vec<String> = Vec::new();
            if !never_seen.is_empty() {
                parts.push(format!(
                    "no coverage data for {} changed file(s) ({})",
                    never_seen.len(),
                    never_seen
                        .iter()
                        .map(|s| s.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
            }
            if !import_changed.is_empty() {
                parts.push(format!(
                    "import-time code changed in {} file(s) ({}) -- every test executes it",
                    import_changed.len(),
                    import_changed
                        .iter()
                        .map(|s| s.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
            }
            return SelectionResult {
                test_ids: ids,
                fallback_reason: Some(format!(
                    "{}; running all {} known tests to stay safe",
                    parts.join("; "),
                    self.all_tests.len()
                )),
            };
        }

        let mut selected: HashSet<String> = self.known_failing().cloned().collect();
        // Each new test file joins the selection as its own PATH: the worker
        // hands a path to pytest, which collects and runs everything in it --
        // complete for the one file whose contents the graph cannot know yet.
        // The run that executes it records real per-test coverage, so the
        // file is ordinary and known from the next invocation on.
        for file in new_test_files {
            selected.insert(file.clone());
        }
        for file in changed_files {
            let Some(tests) = self.file_to_tests.get(file) else {
                continue;
            };
            let present = available.and_then(|a| a.get(file));
            let recorded = self.file_test_regions.get(file);
            // Import-time regions apply to EVERY test covering this file, so they
            // are checked once here rather than per test. If any of them is gone,
            // no test covering the file can be skipped: import-time code runs for
            // all of them.
            // ABSENCE MEANS UNCERTAIN, NOT "NOTHING TO SEE HERE". No record for a
            // file means nitro has never measured what that file runs at import --
            // which is not evidence that it runs nothing, and reading it that way
            // is what let one selective run silently reinstate the import-time
            // hole. A file that genuinely has no import-executed definitions gets
            // an explicit EMPTY record from the run that measured it, and an empty
            // record is vacuously satisfied. So "measured, nothing" and "never
            // measured" are now different states, and only the first can let a test
            // be skipped.
            let import_intact = match (present, self.file_import_regions.get(file)) {
                (Some(present), Some(regions)) => regions.iter().all(|r| present.contains(r)),
                _ => false,
            };
            for test in tests {
                let unaffected = import_intact
                    && match (present, recorded.and_then(|r| r.get(test))) {
                        (Some(present), Some(regions)) => {
                            !regions.is_empty() && regions.iter().all(|r| present.contains(r))
                        }
                        _ => false,
                    };
                if !unaffected {
                    selected.insert(test.clone());
                }
            }
        }
        let mut ids: Vec<String> = selected.into_iter().collect();
        ids.sort();
        SelectionResult {
            test_ids: ids,
            fallback_reason: None,
        }
    }

    /// The region hashes recorded for one (file, test) pair, exactly as
    /// `record_covered_regions` last stored them. Read-only; exists so failure
    /// attribution can compare a failing test's freshly-executed blocks against
    /// what its dependencies looked like BEFORE this run's records overwrite it.
    /// Every test id known to cover `file`. Read-only; exists for
    /// `nitrod::run`'s new-test detection (a changed test file whose current
    /// `def test_*` names include one no known id mentions contains a test
    /// the graph has never seen).
    pub fn tests_covering(&self, file: &str) -> Option<&HashSet<String>> {
        self.file_to_tests.get(file)
    }

    pub fn recorded_regions(&self, file: &str, test_id: &str) -> Option<&Vec<String>> {
        self.file_test_regions
            .get(file)
            .and_then(|per_test| per_test.get(test_id))
    }

    /// Removes `test_id` from the graph entirely: it's forgotten from
    /// `all_tests` (so it never again appears in a fallback "run everything"
    /// selection) and from every `file_to_tests` entry's coverage set (so it
    /// never again gets selected for a file it used to cover).
    ///
    /// Deliberately does NOT touch `known_files` -- a file stays "known" (keyed
    /// on "have we ever recorded coverage for this file", not "does it
    /// currently have any tests") even if every test that used to cover it gets
    /// pruned. If that file changes again with zero tests currently covering
    /// it, selecting zero tests for it with no fallback is correct: it
    /// reflects real information (no currently-known test covers it), not a
    /// bug -- see `a_file_with_all_its_tests_pruned_selects_nothing_but_does_not_fall_back`
    /// below.
    ///
    /// Callers must only call this once a test ID has been empirically
    /// confirmed gone (e.g. absent from a real, successful whole-suite `pytest
    /// --collect-only` pass) -- never as a guess. A wrongly-pruned-but-still-real
    /// test ID is exactly the class of silent under-selection this whole crate
    /// exists to prevent.
    pub fn prune_test(&mut self, test_id: &str) {
        self.dirty = true;
        self.failing_tests.remove(test_id);
        // A confirmed-gone test has nothing left to resolve or announce: a
        // deleted failing test is not "fixed in the background", it's gone,
        // and leaving it here would announce a resolution for an id no run
        // can ever show again.
        self.reported_failing.remove(test_id);
        self.all_tests.remove(test_id);
        for tests in self.file_to_tests.values_mut() {
            tests.remove(test_id);
        }
        // The same removal for the region records, through the same loop shape
        // rather than a second mechanism: a pruned test that kept its recorded
        // regions would leave `graph.json` growing forever with entries for a
        // test the graph has otherwise forgotten, and would hand a resurrected ID
        // (same name, new body) a dependency record describing the OLD body.
        self.file_test_regions.retain(|_, per_test| {
            per_test.remove(test_id);
            !per_test.is_empty()
        });
        // A pruned test has been confirmed gone from the codebase, so its cached
        // passes describe a test that no longer exists. Dropping them keeps the
        // cache from ever answering for an ID the graph has otherwise forgotten,
        // and stops the entry leaking in `graph.json` forever.
        self.pass_fingerprints.remove(test_id);
        // Same reasoning as the fingerprints: a duration for a test that no
        // longer exists is dead weight in graph.json, and a resurrected ID
        // deserves a fresh measurement, not the old body's cost.
        self.test_durations.remove(test_id);
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string(self).expect("DependencyGraph serialization is infallible")
    }

    pub fn from_json(json: &str) -> anyhow::Result<Self> {
        Ok(serde_json::from_str(json)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The import-only-file gate (task #144, measured on wrapt): a file with
    /// no per-test coverage anywhere -- a pure re-export `__init__.py` --
    /// used to trip the unknown-file fallback on EVERY edit, comments
    /// included (1190 tests for a trailing `# probe`). With a recorded
    /// import record (regions + preamble), a change whose import-visible
    /// surface is byte-identical selects nothing; any missing hash -- a
    /// module-level edit, i.e. a changed preamble -- still runs everything,
    /// under a reason that names the import-time change instead of claiming
    /// "no coverage data".
    #[test]
    fn an_import_only_file_with_intact_import_surface_skips_the_fallback() {
        let mut g = DependencyGraph::new();
        g.record_coverage("test_a", &["src/lib.py".to_string()]);
        // src/pkg/__init__.py: measured at import, never in per-test coverage.
        g.record_import_regions("src/pkg/__init__.py", Some(vec!["region-r1".to_string()]));
        g.record_import_preamble("src/pkg/__init__.py", "preamble-p1".to_string());

        // Comment edit: whole-file hash changed, but every import-visible
        // hash is still offered by the current scan.
        let intact = HashMap::from([(
            "src/pkg/__init__.py".to_string(),
            HashSet::from(["preamble-p1".to_string(), "region-r1".to_string()]),
        )]);
        let result =
            g.impacted_tests_with_regions(&["src/pkg/__init__.py".to_string()], Some(&intact));
        assert_eq!(result.fallback_reason, None, "{result:?}");
        assert!(
            result.test_ids.is_empty(),
            "an import-invisible change selects nothing: {result:?}"
        );

        // Module-level edit: the preamble hash is gone from the scan even
        // though the recorded regions survive. MUST fall back -- the regions
        // deliberately exclude module-level statements, so their intactness
        // alone proves nothing.
        let preamble_changed = HashMap::from([(
            "src/pkg/__init__.py".to_string(),
            HashSet::from(["preamble-p2".to_string(), "region-r1".to_string()]),
        )]);
        let result = g.impacted_tests_with_regions(
            &["src/pkg/__init__.py".to_string()],
            Some(&preamble_changed),
        );
        let reason = result
            .fallback_reason
            .expect("a module-level edit must fall back");
        assert!(
            reason.contains("import-time code changed"),
            "the reason must name the real cause, not claim missing data: {reason}"
        );
        assert_eq!(result.test_ids, vec!["test_a".to_string()]);
    }

    /// The gate trusts nothing it cannot verify: no recorded preamble (a
    /// graph written before the field existed), or no scan blocks for the
    /// file (a `.pyi` stub -- read as DATA by its consumers, invisible to
    /// any trace), still falls back with the no-coverage reason.
    #[test]
    fn the_import_only_gate_refuses_without_full_evidence() {
        let mut g = DependencyGraph::new();
        g.record_coverage("test_a", &["src/lib.py".to_string()]);
        // Regions recorded but NO preamble: pre-upgrade graph shape.
        g.record_import_regions("src/pkg/__init__.py", Some(vec!["region-r1".to_string()]));

        let intact = HashMap::from([(
            "src/pkg/__init__.py".to_string(),
            HashSet::from(["preamble-p1".to_string(), "region-r1".to_string()]),
        )]);
        let result =
            g.impacted_tests_with_regions(&["src/pkg/__init__.py".to_string()], Some(&intact));
        assert!(
            result.fallback_reason.is_some(),
            "no recorded preamble = never measured under this scheme = fall back: {result:?}"
        );

        // A .pyi stub: nothing recorded, no blocks in the scan either.
        let result = g.impacted_tests_with_regions(
            &["src/stubs/__init__.pyi".to_string()],
            Some(&HashMap::new()),
        );
        let reason = result.fallback_reason.expect(".pyi must fall back");
        assert!(reason.contains("no coverage data"), "{reason}");
    }

    /// New-test-file narrowing (task #144's second measured case): a
    /// brand-new `test_*.py` no longer runs the whole known suite -- it joins
    /// the selection as its own path (pytest collects and runs everything in
    /// it), next to the normal selection for the known files. The narrowing
    /// applies ONLY when every unknown is a new test file: any opaque
    /// unknown in the same change set -- a source file, a `conftest.py` --
    /// keeps the full fallback.
    #[test]
    fn a_new_test_file_selects_itself_instead_of_everything() {
        let mut g = DependencyGraph::new();
        g.record_coverage("test_a", &["src/lib.py".to_string()]);

        let result =
            g.impacted_tests_with_regions(&["tests/test_new_feature.py".to_string()], None);
        assert_eq!(result.fallback_reason, None, "{result:?}");
        assert_eq!(
            result.test_ids,
            vec!["tests/test_new_feature.py".to_string()]
        );

        // Alongside a known changed file: normal selection for the known
        // file, the path for the new one.
        let result = g.impacted_tests_with_regions(
            &[
                "src/lib.py".to_string(),
                "tests/test_new_feature.py".to_string(),
            ],
            None,
        );
        assert_eq!(result.fallback_reason, None, "{result:?}");
        let mut expected = vec![
            "test_a".to_string(),
            "tests/test_new_feature.py".to_string(),
        ];
        expected.sort();
        assert_eq!(result.test_ids, expected);

        // A new conftest.py (or any non-test-pattern unknown) in the same
        // change set: full fallback, no narrowing.
        let result = g.impacted_tests_with_regions(
            &[
                "tests/test_new_feature.py".to_string(),
                "tests/conftest.py".to_string(),
            ],
            None,
        );
        assert!(
            result.fallback_reason.is_some(),
            "a new conftest can reach into every test -- must fall back: {result:?}"
        );
    }

    #[test]
    fn a_new_test_file_outside_every_known_test_directory_keeps_the_fallback() {
        let mut g = DependencyGraph::new();
        // Realistic ids: file path prefix, so the known test directory is
        // "tests" -- NOT the repo root the synthetic bare ids above imply.
        g.record_coverage("tests/test_basic.py::test_a", &["src/lib.py".to_string()]);

        // Same directory as known tests: narrowed.
        let result = g.impacted_tests_with_regions(&["tests/test_new.py".to_string()], None);
        assert_eq!(result.fallback_reason, None, "{result:?}");
        assert_eq!(result.test_ids, vec!["tests/test_new.py".to_string()]);

        // Subdirectory OF a known test directory: still narrowed (pytest
        // collecting tests/ collects tests/sub/ too).
        let result = g.impacted_tests_with_regions(&["tests/sub/test_new.py".to_string()], None);
        assert_eq!(result.fallback_reason, None, "{result:?}");
        assert_eq!(result.test_ids, vec!["tests/sub/test_new.py".to_string()]);

        // A directory pytest may never collect (custom testpaths, an excluded
        // examples/ tree, an agent's scratch dir): explicit-by-path dispatch
        // would run it where the fallback's discovery would skip it, and a
        // failure there becomes a standing failure `--all` can never clear.
        // Full fallback instead -- slower, never wrong.
        let result = g.impacted_tests_with_regions(&["examples/test_new.py".to_string()], None);
        assert!(
            result.fallback_reason.is_some(),
            "a test file outside every known test directory must keep the fallback: {result:?}"
        );
        // Repo root likewise (no known test file lives at the root here).
        let result = g.impacted_tests_with_regions(&["test_scratch.py".to_string()], None);
        assert!(result.fallback_reason.is_some(), "{result:?}");
    }

    #[test]
    fn test_file_pattern_matches_pytests_defaults_and_nothing_looser() {
        assert!(is_test_file_path("tests/test_foo.py"));
        assert!(is_test_file_path("test_foo.py"));
        assert!(is_test_file_path("tests/core/foo_test.py"));
        assert!(!is_test_file_path("tests/conftest.py"));
        assert!(!is_test_file_path("src/lib.py"));
        assert!(!is_test_file_path("tests/test_data.json"));
        assert!(!is_test_file_path("contest.py"));
        assert!(!is_test_file_path("src/latest.py"));
    }

    #[test]
    fn durations_persist_across_serialization_and_die_with_their_test() {
        let mut g = DependencyGraph::new();
        g.record_coverage("test_a", &["src/foo.py".to_string()]);
        g.record_duration("test_a", 1234);

        let reloaded = DependencyGraph::from_json(&g.to_json()).unwrap();
        assert_eq!(reloaded.test_durations().get("test_a"), Some(&1234));

        let mut pruned = reloaded;
        pruned.prune_test("test_a");
        assert!(
            pruned.test_durations().is_empty(),
            "a pruned test's duration must not leak in graph.json forever"
        );
    }

    #[test]
    fn recording_an_unchanged_duration_does_not_dirty_the_graph() {
        let mut g = DependencyGraph::new();
        g.record_duration("test_a", 50);
        // Simulate a save so the dirty bit is clean.
        g.mark_saved();
        g.record_duration("test_a", 50);
        assert!(
            !g.is_dirty(),
            "re-recording an identical duration must not force a graph.json rewrite"
        );
        g.record_duration("test_a", 51);
        assert!(g.is_dirty());
    }

    #[test]
    fn a_test_is_selected_when_its_covered_file_changed() {
        let mut g = DependencyGraph::new();
        g.record_coverage("test_a", &["src/foo.py".to_string()]);
        g.record_coverage("test_b", &["src/bar.py".to_string()]);

        let result = g.impacted_tests(&["src/foo.py".to_string()]);
        assert_eq!(result.test_ids, vec!["test_a".to_string()]);
        assert_eq!(result.fallback_reason, None);
    }

    // NOTE: the brief's literal version of this test recorded coverage only
    // for `test_a` -> `src/foo.py` and then asserted that changing
    // `src/unrelated.py` (a file NEVER passed to `record_coverage`, i.e.
    // genuinely unknown to the graph) selects no tests. That directly
    // contradicts the safety invariant and the brief's own reference
    // implementation: an unknown changed file must trigger the fallback
    // (run every known test), so the original assertion is unsatisfiable
    // without weakening the invariant -- see the task report for the
    // verified compile/run evidence. Fixed here by making `src/unrelated.py`
    // a KNOWN file (covered by a different test) so the scenario actually
    // exercises "a known-but-not-covering file doesn't select an unrelated
    // test," which is what the test's name says it's testing.
    #[test]
    fn a_test_is_not_selected_when_its_files_did_not_change() {
        let mut g = DependencyGraph::new();
        g.record_coverage("test_a", &["src/foo.py".to_string()]);
        g.record_coverage("test_b", &["src/unrelated.py".to_string()]);

        let result = g.impacted_tests(&["src/unrelated.py".to_string()]);
        assert_eq!(result.test_ids, vec!["test_b".to_string()]);
        assert!(!result.test_ids.contains(&"test_a".to_string()));
        assert_eq!(result.fallback_reason, None);
    }

    #[test]
    fn a_test_covering_multiple_files_is_selected_if_any_of_them_changed() {
        let mut g = DependencyGraph::new();
        g.record_coverage(
            "test_a",
            &["src/foo.py".to_string(), "src/shared.py".to_string()],
        );

        let result = g.impacted_tests(&["src/shared.py".to_string()]);
        assert_eq!(result.test_ids, vec!["test_a".to_string()]);
    }

    /// THE SAFETY INVARIANT: a changed file the graph has never seen before means
    /// confident coverage cannot be established for it -- every known test must run,
    /// and the caller must be told this happened via `fallback_reason`, not left to
    /// infer it. Silence on an unknown file must never be interpreted as "safe to skip."
    #[test]
    fn an_unknown_changed_file_forces_every_known_test_to_run() {
        let mut g = DependencyGraph::new();
        g.record_coverage("test_a", &["src/foo.py".to_string()]);
        g.record_coverage("test_b", &["src/bar.py".to_string()]);

        let result = g.impacted_tests(&["src/brand_new_file.py".to_string()]);
        let mut ids = result.test_ids.clone();
        ids.sort();
        assert_eq!(ids, vec!["test_a".to_string(), "test_b".to_string()]);
        assert!(
            result.fallback_reason.is_some(),
            "must explain why it fell back to running everything"
        );
    }

    #[test]
    fn an_empty_graph_with_any_changed_file_falls_back_to_running_everything() {
        let g = DependencyGraph::new();
        let result = g.impacted_tests(&["src/anything.py".to_string()]);
        assert!(result.test_ids.is_empty()); // nothing recorded yet, nothing to select
        assert!(result.fallback_reason.is_some());
    }

    #[test]
    fn no_changed_files_at_all_selects_nothing_and_does_not_fall_back() {
        let mut g = DependencyGraph::new();
        g.record_coverage("test_a", &["src/foo.py".to_string()]);
        let result = g.impacted_tests(&[]);
        assert!(result.test_ids.is_empty());
        assert_eq!(result.fallback_reason, None);
    }

    #[test]
    fn graph_round_trips_through_json() {
        let mut g = DependencyGraph::new();
        g.record_coverage("test_a", &["src/foo.py".to_string()]);
        let json = g.to_json();
        let g2 = DependencyGraph::from_json(&json).unwrap();
        let result = g2.impacted_tests(&["src/foo.py".to_string()]);
        assert_eq!(result.test_ids, vec!["test_a".to_string()]);
    }

    /// The client-shown failure state and the background-run note must
    /// survive a daemon restart exactly like the failing set does: a
    /// `reported_failing` held only in memory would re-mislabel every
    /// failure it tracked, and a note that vanished on restart would
    /// re-break the "0 selected after a real edit" explanation.
    #[test]
    fn reported_failures_and_background_note_round_trip_through_json() {
        let mut g = DependencyGraph::new();
        g.record_coverage("test_a", &["src/foo.py".to_string()]);
        g.record_verdict("test_a", false);
        g.reconcile_reported_failures(&HashMap::from([("test_a".to_string(), false)]));
        g.record_background_run(crate::protocol::BackgroundRunNote {
            changed_files: vec!["src/foo.py".to_string()],
            selected: 7,
            failed: 1,
            run_all: false,
        });

        let g2 = DependencyGraph::from_json(&g.to_json()).unwrap();
        assert!(g2.reported_failing_contains("test_a"));
        assert_eq!(g2.last_background_run(), g.last_background_run());
        assert_eq!(g2.last_background_run().unwrap().selected, 7);
    }

    /// The false-green announcement contract at the graph level: reported +
    /// no-longer-failing + not in this response = announced resolved, and
    /// the announcement empties the slot so it happens exactly once.
    #[test]
    fn reconcile_announces_a_background_resolution_exactly_once() {
        let mut g = DependencyGraph::new();
        g.record_coverage("test_red", &["src/foo.py".to_string()]);
        g.record_verdict("test_red", false);
        assert!(g
            .reconcile_reported_failures(&HashMap::from([("test_red".to_string(), false)]))
            .is_empty());
        // A background run clears the failure without any client seeing it.
        g.record_verdict("test_red", true);

        let resolved = g.reconcile_reported_failures(&HashMap::new());
        assert_eq!(resolved, vec!["test_red".to_string()]);
        assert!(
            g.reconcile_reported_failures(&HashMap::new()).is_empty(),
            "announced once, then quiet"
        );
        assert!(!g.reported_failing_contains("test_red"));
    }

    // --- per-file content hashes: "changed since nitro's own last run" ---

    /// The hashes have to survive the same round trip `known_files`/`file_to_tests`
    /// do, or the growth bug comes straight back on every daemon restart: an empty
    /// hash map makes every file read as changed again.
    #[test]
    fn file_hashes_round_trip_through_json() {
        let mut g = DependencyGraph::new();
        g.record_coverage("test_a", &["src/foo.py".to_string()]);
        g.record_file_hashes(HashMap::from([(
            "src/foo.py".to_string(),
            "hash-of-foo".to_string(),
        )]));

        let g2 = DependencyGraph::from_json(&g.to_json()).unwrap();
        assert_eq!(
            g2.file_hashes().get("src/foo.py"),
            Some(&"hash-of-foo".to_string())
        );
    }

    /// A `.nitro/graph.json` written before `file_hashes` existed must still load.
    /// It comes back with an empty map, which reads as "every file changed" on the
    /// next run -- one over-selecting fallback run on upgrade, then it settles.
    /// Failing to deserialize instead would be worse in a subtler way: `persist::load`
    /// swallows a parse error into a brand-new empty graph, silently discarding
    /// every file's accumulated coverage as well.
    #[test]
    fn a_graph_json_written_before_file_hashes_existed_still_loads() {
        let legacy = r#"{"file_to_tests":{"src/foo.py":["test_a"]},"all_tests":["test_a"],"known_files":["src/foo.py"]}"#;
        let g = DependencyGraph::from_json(legacy)
            .expect("a pre-file_hashes graph.json must still deserialize");

        assert!(g.file_hashes().is_empty());
        // The coverage data it did carry must be intact, not silently dropped.
        let result = g.impacted_tests(&["src/foo.py".to_string()]);
        assert_eq!(result.test_ids, vec!["test_a".to_string()]);
        assert_eq!(result.fallback_reason, None);
    }

    /// Recording hashes must replace, not merge. A file that has been deleted drops
    /// out of the fresh scan, and if its stale entry lingered it would be reported
    /// as changed on every single subsequent run -- exactly the never-resetting
    /// changed-files set this mechanism replaces.
    #[test]
    fn recording_file_hashes_replaces_the_previous_scan_rather_than_merging_into_it() {
        let mut g = DependencyGraph::new();
        g.record_file_hashes(HashMap::from([
            ("src/foo.py".to_string(), "h1".to_string()),
            ("src/deleted.py".to_string(), "h2".to_string()),
        ]));
        g.record_file_hashes(HashMap::from([(
            "src/foo.py".to_string(),
            "h1".to_string(),
        )]));

        assert_eq!(g.file_hashes().len(), 1);
        assert!(!g.file_hashes().contains_key("src/deleted.py"));
    }

    /// The hash map must be inert with respect to selection. `impacted_tests` keys
    /// its fallback on `known_files` alone, and recording a hash for a file must
    /// never be mistaken for having coverage for it -- otherwise the new mechanism
    /// would suppress the very fallback the brief protects.
    #[test]
    fn recording_a_file_hash_does_not_make_the_file_known_to_the_selection_logic() {
        let mut g = DependencyGraph::new();
        g.record_coverage("test_a", &["src/foo.py".to_string()]);
        g.record_file_hashes(HashMap::from([(
            "src/never_covered.py".to_string(),
            "h".to_string(),
        )]));

        assert!(!g.known_files().contains("src/never_covered.py"));
        let result = g.impacted_tests(&["src/never_covered.py".to_string()]);
        assert!(
            result.fallback_reason.is_some(),
            "a file with a recorded hash but no coverage must still trip the unknown-file fallback: {result:?}"
        );
        assert_eq!(result.test_ids, vec!["test_a".to_string()]);
    }

    // --- Extra edge cases beyond the brief, added while stress-testing the
    // safety invariant per the task's self-review instructions. ---

    /// A mix of one known file and one unknown file must still trigger the
    /// full fallback (every known test), not just the tests that cover the
    /// known file. A buggy implementation might only check "are ALL changed
    /// files unknown" instead of "is ANY changed file unknown", which would
    /// silently under-select here.
    #[test]
    fn a_mix_of_known_and_unknown_changed_files_falls_back_to_running_everything() {
        let mut g = DependencyGraph::new();
        g.record_coverage("test_a", &["src/foo.py".to_string()]);
        g.record_coverage("test_b", &["src/bar.py".to_string()]);

        let result = g.impacted_tests(&["src/foo.py".to_string(), "src/never_seen.py".to_string()]);
        let mut ids = result.test_ids.clone();
        ids.sort();
        assert_eq!(ids, vec!["test_a".to_string(), "test_b".to_string()]);
        assert!(result.fallback_reason.is_some());
    }

    /// Recording coverage for the same test twice (e.g. across two separate
    /// test runs that each touch different files) must accumulate coverage,
    /// not overwrite it. If a later `record_coverage` call replaced the
    /// test's file set instead of extending it, a file from an earlier run
    /// would silently stop mapping to a test that still depends on it.
    #[test]
    fn recording_coverage_for_the_same_test_twice_accumulates_files() {
        let mut g = DependencyGraph::new();
        g.record_coverage("test_a", &["src/foo.py".to_string()]);
        g.record_coverage("test_a", &["src/bar.py".to_string()]);

        let result_foo = g.impacted_tests(&["src/foo.py".to_string()]);
        assert_eq!(result_foo.test_ids, vec!["test_a".to_string()]);
        assert_eq!(result_foo.fallback_reason, None);

        let result_bar = g.impacted_tests(&["src/bar.py".to_string()]);
        assert_eq!(result_bar.test_ids, vec!["test_a".to_string()]);
        assert_eq!(result_bar.fallback_reason, None);
    }

    /// known_files() must reflect every file coverage has ever been recorded
    /// for, since impacted_tests uses exactly this set to decide when to
    /// fall back.
    #[test]
    fn known_files_reflects_all_recorded_files() {
        let mut g = DependencyGraph::new();
        g.record_coverage(
            "test_a",
            &["src/foo.py".to_string(), "src/shared.py".to_string()],
        );
        g.record_coverage("test_b", &["src/bar.py".to_string()]);

        let mut known: Vec<String> = g.known_files().into_iter().collect();
        known.sort();
        assert_eq!(
            known,
            vec![
                "src/bar.py".to_string(),
                "src/foo.py".to_string(),
                "src/shared.py".to_string()
            ]
        );
    }

    // --- prune_test: bug-1 fix (deleted/renamed tests must not live forever) ---

    /// A pruned test must stop appearing in the fallback "run everything"
    /// selection -- that fallback selects from `all_tests`, and a stale ID
    /// there is exactly what let a genuinely-deleted test get handed to
    /// pytest as an explicit node ID months after it stopped existing.
    #[test]
    fn a_pruned_test_no_longer_appears_in_the_fallback_selection() {
        let mut g = DependencyGraph::new();
        g.record_coverage("test_a", &["src/foo.py".to_string()]);
        g.record_coverage("test_b", &["src/bar.py".to_string()]);
        g.prune_test("test_a");

        // An unrelated unknown file still trips the safety-invariant fallback,
        // but the fallback set itself must no longer contain the pruned test.
        let result = g.impacted_tests(&["src/never_seen.py".to_string()]);
        assert_eq!(result.test_ids, vec!["test_b".to_string()]);
        assert!(result.fallback_reason.is_some());
    }

    /// A pruned test must also stop being selected for the specific files it
    /// used to cover -- this is the direct fix for the real bug: a stale test
    /// ID surviving in `file_to_tests` is exactly what got handed to pytest
    /// as an explicit node ID for a file that changed again after the test
    /// was deleted.
    #[test]
    fn a_pruned_test_is_no_longer_selected_for_the_file_it_used_to_cover() {
        let mut g = DependencyGraph::new();
        g.record_coverage("test_a", &["src/foo.py".to_string()]);
        g.prune_test("test_a");

        let result = g.impacted_tests(&["src/foo.py".to_string()]);
        assert!(
            result.test_ids.is_empty(),
            "pruned test must not be selected: {result:?}"
        );
        assert_eq!(
            result.fallback_reason, None,
            "src/foo.py is still a known file (only its tests were pruned), so this must NOT fall back"
        );
    }

    /// THE ADVERSARIAL CASE this fix exists to get right: `known_files` must
    /// be untouched by pruning. A buggy implementation might also drop the
    /// file from `known_files` once it has zero remaining tests, which would
    /// silently flip a "confidently zero tests cover this file" result into a
    /// spurious safety-invariant fallback (over-selection is safe; a change in
    /// *meaning* of the result is still a regression the graph's callers rely
    /// on not happening) -- or worse, in some other implementation shape,
    /// accidentally suppress the fallback where it's actually needed. Proven
    /// directly against `known_files()` rather than only inferring it from
    /// `impacted_tests`.
    #[test]
    fn pruning_a_tests_only_coverage_for_a_file_does_not_remove_the_file_from_known_files() {
        let mut g = DependencyGraph::new();
        g.record_coverage("test_a", &["src/foo.py".to_string()]);
        assert!(g.known_files().contains("src/foo.py"));

        g.prune_test("test_a");

        assert!(
            g.known_files().contains("src/foo.py"),
            "known_files must be untouched by pruning -- a file stays known even with zero remaining tests"
        );
    }

    /// Explicit restatement of the doc comment's contract in test form: once a
    /// file has had all its covering tests pruned, a future change to that
    /// file selects zero tests with NO fallback -- that is correct behavior
    /// (real information: no currently-known test covers it), not a new bug.
    #[test]
    fn a_file_with_all_its_tests_pruned_selects_nothing_but_does_not_fall_back() {
        let mut g = DependencyGraph::new();
        g.record_coverage("test_a", &["src/foo.py".to_string()]);
        g.record_coverage("test_b", &["src/foo.py".to_string()]);
        g.prune_test("test_a");
        g.prune_test("test_b");

        let result = g.impacted_tests(&["src/foo.py".to_string()]);
        assert_eq!(result.test_ids, Vec::<String>::new());
        assert_eq!(result.fallback_reason, None);
    }

    /// Pruning a test that covers multiple files must remove it from every one
    /// of them, not just the first. A per-file-only removal would leave a
    /// stale ID reachable through whichever file wasn't touched.
    #[test]
    fn pruning_removes_the_test_from_every_file_it_covered() {
        let mut g = DependencyGraph::new();
        g.record_coverage(
            "test_a",
            &[
                "src/foo.py".to_string(),
                "src/bar.py".to_string(),
                "src/baz.py".to_string(),
            ],
        );
        g.prune_test("test_a");

        for file in ["src/foo.py", "src/bar.py", "src/baz.py"] {
            let result = g.impacted_tests(&[file.to_string()]);
            assert!(
                result.test_ids.is_empty(),
                "test_a must be gone from {file}: {result:?}"
            );
            assert_eq!(result.fallback_reason, None);
        }
    }

    /// Pruning one test must never disturb another test's coverage of the same
    /// file -- this is the "loud crash, never silent under-selection" property
    /// applied to the pruning path itself: a buggy `prune_test` that cleared
    /// the whole file's entry instead of removing just one ID from its set
    /// would silently drop a still-real test from future selection.
    #[test]
    fn pruning_one_test_does_not_affect_another_tests_coverage_of_the_same_file() {
        let mut g = DependencyGraph::new();
        g.record_coverage("test_a", &["src/foo.py".to_string()]);
        g.record_coverage("test_b", &["src/foo.py".to_string()]);
        g.prune_test("test_a");

        let result = g.impacted_tests(&["src/foo.py".to_string()]);
        assert_eq!(result.test_ids, vec!["test_b".to_string()]);
        assert_eq!(result.fallback_reason, None);
    }

    /// Pruning a test ID the graph never recorded in the first place must be a
    /// harmless no-op -- it must not panic and must not perturb any existing
    /// state. Defensive: the daemon-side caller computes "missing" IDs from a
    /// real collect-only pass, but there's no reason `prune_test` itself
    /// should assume its caller always gets that right.
    #[test]
    fn pruning_an_unknown_test_id_is_a_harmless_no_op() {
        let mut g = DependencyGraph::new();
        g.record_coverage("test_a", &["src/foo.py".to_string()]);
        g.prune_test("test_never_existed");

        let result = g.impacted_tests(&["src/foo.py".to_string()]);
        assert_eq!(result.test_ids, vec!["test_a".to_string()]);
        assert_eq!(result.fallback_reason, None);
    }

    // --- the result cache: skipping execution of a test already known to pass on
    // exactly this content ---

    /// Convenience for the cache tests: record a pass for `test_id` against the
    /// graph's current coverage, with the tree in the state `current` describes.
    fn record_pass_now(g: &mut DependencyGraph, test_id: &str, current: &HashMap<String, String>) {
        let index = g.dependency_index();
        g.record_pass(test_id, &index, current);
    }

    fn cache_hit(g: &DependencyGraph, test_id: &str, current: &HashMap<String, String>) -> bool {
        g.has_cached_pass(test_id, &g.dependency_index(), current)
    }

    /// Review finding: a lost TARGETED run's dispatch list holds the agent's
    /// own path-shaped strings, and the exact-key wipe no-ops on those --
    /// leaving a cached pass for a test the lost run may have watched fail.
    /// The `_matching` wipe must catch node IDs under a file target and under
    /// a directory target alike.
    #[test]
    fn a_path_shaped_dispatch_target_wipes_the_cached_passes_under_it() {
        let mut g = DependencyGraph::new();
        g.record_coverage("tests/test_a.py::test_x", &["src/lib.py".to_string()]);
        g.record_coverage("tests/test_b.py::test_y", &["src/lib.py".to_string()]);
        let current = tree(&[
            ("src/lib.py", "h1"),
            ("tests/test_a.py", "h2"),
            ("tests/test_b.py", "h3"),
        ]);
        record_pass_now(&mut g, "tests/test_a.py::test_x", &current);
        record_pass_now(&mut g, "tests/test_b.py::test_y", &current);
        assert!(cache_hit(&g, "tests/test_a.py::test_x", &current));

        // File-shaped target wipes exactly its own tests.
        g.record_non_pass_matching("tests/test_a.py");
        assert!(
            !cache_hit(&g, "tests/test_a.py::test_x", &current),
            "the file target must wipe the node ids under it"
        );
        assert!(
            cache_hit(&g, "tests/test_b.py::test_y", &current),
            "an unrelated file's cache survives"
        );

        // Directory-shaped target wipes everything under the directory.
        g.record_non_pass_matching("tests/");
        assert!(!cache_hit(&g, "tests/test_b.py::test_y", &current));
    }

    fn tree(entries: &[(&str, &str)]) -> HashMap<String, String> {
        entries
            .iter()
            .map(|(path, hash)| (path.to_string(), hash.to_string()))
            .collect()
    }

    /// The inverse mapping the cache is built on. It is derived from
    /// `file_to_tests` on every call rather than stored, so it cannot drift out of
    /// sync with the coverage data selection itself uses -- a smaller stored inverse
    /// would let the cache declare a test's inputs unchanged while ignoring a file
    /// that really changed.
    #[test]
    fn the_dependency_index_is_the_exact_inverse_of_the_coverage_map() {
        let mut g = DependencyGraph::new();
        g.record_coverage(
            "test_a",
            &["src/foo.py".to_string(), "src/shared.py".to_string()],
        );
        g.record_coverage("test_b", &["src/shared.py".to_string()]);

        let index = g.dependency_index();
        assert_eq!(
            index
                .get("test_a")
                .unwrap()
                .iter()
                .cloned()
                .collect::<Vec<_>>(),
            vec!["src/foo.py", "src/shared.py"]
        );
        assert_eq!(
            index
                .get("test_b")
                .unwrap()
                .iter()
                .cloned()
                .collect::<Vec<_>>(),
            vec!["src/shared.py"]
        );
        assert_eq!(index.len(), 2);
    }

    /// The basic contract: a test that has been observed to pass, whose dependency
    /// files still hold exactly the same content, need not be run again.
    #[test]
    fn a_test_that_passed_on_exactly_this_content_is_cache_eligible() {
        let mut g = DependencyGraph::new();
        g.record_coverage(
            "test_a",
            &["src/foo.py".to_string(), "test_foo.py".to_string()],
        );
        let state = tree(&[("src/foo.py", "h-foo-1"), ("test_foo.py", "h-test-1")]);
        record_pass_now(&mut g, "test_a", &state);

        assert!(cache_hit(&g, "test_a", &state));
    }

    /// A test nitro has never seen pass must always run. "No record" is not
    /// "unchanged", and the whole crate resolves absence of evidence toward running.
    #[test]
    fn a_test_with_no_recorded_pass_is_never_cache_eligible() {
        let mut g = DependencyGraph::new();
        g.record_coverage("test_a", &["src/foo.py".to_string()]);
        let state = tree(&[("src/foo.py", "h-foo-1")]);

        assert!(
            !cache_hit(&g, "test_a", &state),
            "a test with no recorded pass must run"
        );
    }

    /// THE FAIL EXCLUSION. A failing run wipes the test's cache outright, so it
    /// keeps running for real -- on the content it failed on AND on content it has
    /// passed on before -- until it demonstrably passes again. A cached failure could
    /// mask a test that has since been fixed by something a content hash cannot see;
    /// there is no equivalent harm in running a test that did not need running.
    #[test]
    fn a_non_pass_wipes_every_cached_pass_for_that_test() {
        let mut g = DependencyGraph::new();
        g.record_coverage("test_a", &["src/foo.py".to_string()]);
        let good = tree(&[("src/foo.py", "h-good")]);
        let broken = tree(&[("src/foo.py", "h-broken")]);

        record_pass_now(&mut g, "test_a", &good);
        assert!(cache_hit(&g, "test_a", &good));

        // The agent breaks foo.py; the test runs and fails.
        g.record_non_pass("test_a");

        assert!(
            !cache_hit(&g, "test_a", &broken),
            "a failure must never be cached"
        );
        assert!(
            !cache_hit(&g, "test_a", &good),
            "after a failure the test must run for real even on content it passed on before -- \
             its last recorded outcome is not a pass"
        );
    }

    /// A skipped test reports as passing but never executed, so the daemon reports it
    /// through `record_non_pass`. Proven here at the graph's own boundary: whatever
    /// the caller's reason, a non-pass leaves nothing cacheable behind.
    #[test]
    fn a_test_that_only_ever_recorded_a_non_pass_is_never_cache_eligible() {
        let mut g = DependencyGraph::new();
        g.record_coverage("test_a", &["src/foo.py".to_string()]);
        let state = tree(&[("src/foo.py", "h-foo-1")]);

        g.record_non_pass("test_a");
        assert!(!cache_hit(&g, "test_a", &state));
    }

    /// THE COMPLETE-DEPENDENCY-SET REQUIREMENT: the fingerprint covers every file the
    /// test depends on, so changing any single one of several is a miss. A cache that
    /// compared only the file that triggered selection, or only the first dependency,
    /// would silently skip a test whose other inputs moved underneath it.
    #[test]
    fn changing_any_single_one_of_several_dependencies_misses_the_cache() {
        let mut g = DependencyGraph::new();
        g.record_coverage(
            "test_a",
            &["a.py".to_string(), "b.py".to_string(), "c.py".to_string()],
        );
        let state = tree(&[("a.py", "h-a-1"), ("b.py", "h-b-1"), ("c.py", "h-c-1")]);
        record_pass_now(&mut g, "test_a", &state);

        for changed in ["a.py", "b.py", "c.py"] {
            let mut moved = state.clone();
            moved.insert(changed.to_string(), "h-different".to_string());
            assert!(
                !cache_hit(&g, "test_a", &moved),
                "a change to {changed} alone must miss the cache"
            );
        }
        assert!(
            cache_hit(&g, "test_a", &state),
            "the untouched state must still hit"
        );
    }

    /// A dependency the current scan has no hash for -- deleted, unreadable, or
    /// outside the scanned tree entirely (the worker leaves such paths absolute, and
    /// the scan never produces an absolute key) -- means the test's inputs cannot be
    /// fully established. That is exactly the "can't establish it, so run it"
    /// condition, not a reason to compare whatever is left.
    #[test]
    fn a_dependency_missing_from_the_current_scan_misses_the_cache() {
        let mut g = DependencyGraph::new();
        g.record_coverage(
            "test_a",
            &["a.py".to_string(), "/outside/lib.py".to_string()],
        );
        let full = tree(&[("a.py", "h-a-1"), ("/outside/lib.py", "h-lib-1")]);
        record_pass_now(&mut g, "test_a", &full);

        let partial = tree(&[("a.py", "h-a-1")]);
        assert!(
            !cache_hit(&g, "test_a", &partial),
            "an unhashable dependency must force a real run"
        );
    }

    /// No coverage at all means no dependency set, which means nothing to compare.
    /// Also the reason a fingerprint is never recorded for such a test in the first
    /// place: an empty set would otherwise fingerprint identically for every test and
    /// match unconditionally.
    #[test]
    fn a_test_with_no_recorded_coverage_is_never_cache_eligible() {
        let mut g = DependencyGraph::new();
        let empty = tree(&[]);
        record_pass_now(&mut g, "test_never_covered", &empty);

        assert!(!cache_hit(&g, "test_never_covered", &empty));
        assert!(!cache_hit(
            &g,
            "test_never_covered",
            &tree(&[("a.py", "h")])
        ));
    }

    /// A test whose dependency set has GROWN since its pass was recorded must run.
    /// The recorded fingerprint describes a smaller set of inputs, so it says nothing
    /// about the new one -- and the new dependency is precisely the file most likely
    /// to have just changed.
    #[test]
    fn a_test_that_gained_a_dependency_since_its_pass_is_not_cache_eligible() {
        let mut g = DependencyGraph::new();
        g.record_coverage("test_a", &["a.py".to_string()]);
        let state = tree(&[("a.py", "h-a-1"), ("b.py", "h-b-1")]);
        record_pass_now(&mut g, "test_a", &state);
        assert!(cache_hit(&g, "test_a", &state));

        // A later run reveals that test_a also touches b.py.
        g.record_coverage("test_a", &["b.py".to_string()]);
        assert!(
            !cache_hit(&g, "test_a", &state),
            "the recorded pass covered only a.py, so it cannot vouch for a dependency set that now includes b.py"
        );
    }

    /// THE CASE THE FEATURE EXISTS FOR, at the graph's own level: an agent applies an
    /// edit, runs, reverts it, and runs again. Recognising the *return* to a state
    /// that already passed requires remembering more than one passing state -- a
    /// single "last pass" slot is overwritten by the intermediate run and can never
    /// hit. Both states must stay live, because the agent may flip between them
    /// repeatedly.
    #[test]
    fn the_cache_remembers_several_passing_states_so_reverting_an_edit_hits() {
        let mut g = DependencyGraph::new();
        g.record_coverage("test_a", &["a.py".to_string()]);
        let before = tree(&[("a.py", "h-before")]);
        let after = tree(&[("a.py", "h-after")]);

        record_pass_now(&mut g, "test_a", &before);
        record_pass_now(&mut g, "test_a", &after);

        assert!(
            cache_hit(&g, "test_a", &after),
            "the most recent passing state must hit"
        );
        assert!(
            cache_hit(&g, "test_a", &before),
            "reverting to an earlier passing state must hit too"
        );
        assert!(
            !cache_hit(&g, "test_a", &tree(&[("a.py", "h-never-seen")])),
            "an unseen state must not hit"
        );
    }

    /// The per-test list is bounded, so a long session cannot grow `graph.json`
    /// without limit. Eviction is oldest-first and can only ever cause a real run.
    #[test]
    fn the_number_of_remembered_passing_states_per_test_is_bounded() {
        let mut g = DependencyGraph::new();
        g.record_coverage("test_a", &["a.py".to_string()]);

        let states: Vec<HashMap<String, String>> = (0..MAX_PASS_FINGERPRINTS_PER_TEST + 3)
            .map(|i| tree(&[("a.py", &format!("h-{i}"))]))
            .collect();
        for state in &states {
            record_pass_now(&mut g, "test_a", state);
        }

        assert!(
            !cache_hit(&g, "test_a", &states[0]),
            "the oldest state must have been evicted"
        );
        assert!(
            cache_hit(&g, "test_a", states.last().unwrap()),
            "the newest state must be retained"
        );
        assert!(
            cache_hit(
                &g,
                "test_a",
                &states[states.len() - MAX_PASS_FINGERPRINTS_PER_TEST]
            ),
            "exactly the cap's worth of most-recent states must be retained"
        );
    }

    /// Re-recording a pass for a state already remembered must refresh it in place,
    /// not append a duplicate. Duplicates would let one repeatedly-confirmed state
    /// fill the whole bounded list and evict every other state the test is known to
    /// pass in -- which happens naturally whenever a test re-runs on unchanged
    /// content because some *other* test's file changed.
    #[test]
    fn re_recording_a_state_already_remembered_does_not_evict_the_others() {
        let mut g = DependencyGraph::new();
        g.record_coverage("test_a", &["a.py".to_string()]);
        let first = tree(&[("a.py", "h-first")]);
        let second = tree(&[("a.py", "h-second")]);

        record_pass_now(&mut g, "test_a", &first);
        for _ in 0..MAX_PASS_FINGERPRINTS_PER_TEST * 2 {
            record_pass_now(&mut g, "test_a", &second);
        }

        assert!(
            cache_hit(&g, "test_a", &first),
            "a repeated confirmation of one state must not evict the others"
        );
        assert!(cache_hit(&g, "test_a", &second));
    }

    /// The cache must survive a daemon restart with the rest of the graph -- it is
    /// persisted through the same `to_json`/`from_json` path as `file_hashes`, not a
    /// parallel store that could get out of step with the coverage it depends on.
    #[test]
    fn cached_passes_round_trip_through_json() {
        let mut g = DependencyGraph::new();
        g.record_coverage("test_a", &["a.py".to_string()]);
        let state = tree(&[("a.py", "h-a-1")]);
        record_pass_now(&mut g, "test_a", &state);

        let g2 = DependencyGraph::from_json(&g.to_json()).unwrap();
        assert!(
            cache_hit(&g2, "test_a", &state),
            "a cached pass must survive serialization"
        );
    }

    /// A `.nitro/graph.json` written before the result cache existed must still load,
    /// carrying its coverage and hashes intact, with an empty cache. An empty cache
    /// just means every selected test runs for real until it next passes -- the
    /// behavior that existed before this feature.
    #[test]
    fn a_graph_json_written_before_the_result_cache_existed_still_loads() {
        let legacy = r#"{"file_to_tests":{"a.py":["test_a"]},"all_tests":["test_a"],"known_files":["a.py"],"file_hashes":{"a.py":"h-a-1"}}"#;
        let g = DependencyGraph::from_json(legacy)
            .expect("a pre-result-cache graph.json must still deserialize");

        assert_eq!(g.file_hashes().get("a.py"), Some(&"h-a-1".to_string()));
        assert!(
            !cache_hit(&g, "test_a", &tree(&[("a.py", "h-a-1")])),
            "a graph with no recorded passes must cache nothing"
        );
        assert_eq!(
            g.impacted_tests(&["a.py".to_string()]).test_ids,
            vec!["test_a".to_string()]
        );
    }

    /// A pruned test has been confirmed gone from the codebase; its cached passes
    /// describe a test that no longer exists and must go with it.
    #[test]
    fn pruning_a_test_forgets_its_cached_passes() {
        let mut g = DependencyGraph::new();
        g.record_coverage("test_a", &["a.py".to_string()]);
        let state = tree(&[("a.py", "h-a-1")]);
        record_pass_now(&mut g, "test_a", &state);

        g.prune_test("test_a");
        g.record_coverage("test_a", &["a.py".to_string()]); // the ID comes back later

        assert!(
            !cache_hit(&g, "test_a", &state),
            "a pruned test's cached passes must not resurface"
        );
    }

    /// The cache must be completely inert with respect to SELECTION. It may only ever
    /// decide whether an already-selected test is executed; if it could reach into
    /// `impacted_tests` it would be able to shrink the selected set itself, which is
    /// the under-selection this crate exists to prevent.
    #[test]
    fn a_cached_pass_never_changes_which_tests_are_selected() {
        let mut g = DependencyGraph::new();
        g.record_coverage("test_a", &["a.py".to_string()]);
        let state = tree(&[("a.py", "h-a-1")]);
        record_pass_now(&mut g, "test_a", &state);

        let result = g.impacted_tests(&["a.py".to_string()]);
        assert_eq!(
            result.test_ids,
            vec!["test_a".to_string()],
            "selection must be unaffected by the cache"
        );
        assert_eq!(result.fallback_reason, None);
    }

    /// Adversarial hand-trace: a test ID gets pruned, then coverage is
    /// recorded again for that exact same ID (e.g. a test with the same name
    /// gets re-created, or the same nodeid is reported by a later run before
    /// the daemon persists the prune -- either way, `record_coverage` must
    /// win). Pruning must not act as a permanent blacklist; it only reflects
    /// "not currently known to exist," and a later `record_coverage` for the
    /// same ID is fresh, real evidence that overrides it.
    #[test]
    fn recording_coverage_again_after_pruning_makes_the_test_selectable_again() {
        let mut g = DependencyGraph::new();
        g.record_coverage("test_a", &["src/foo.py".to_string()]);
        g.prune_test("test_a");
        assert!(g
            .impacted_tests(&["src/foo.py".to_string()])
            .test_ids
            .is_empty());

        g.record_coverage("test_a", &["src/foo.py".to_string()]);
        let result = g.impacted_tests(&["src/foo.py".to_string()]);
        assert_eq!(result.test_ids, vec!["test_a".to_string()]);
        assert_eq!(result.fallback_reason, None);
    }
}

#[cfg(test)]
mod failing_test_reselection {
    use super::*;

    /// The testmon contract, found missing by the 10-repo OSS soak as a real
    /// false negative: a test whose last execution FAILED joins every later
    /// selection -- including a run with no relevant change at all -- until a
    /// real execution observes it passing. Pruning it (deleted test) also
    /// forgets it, and the set survives a JSON round trip so a daemon restart
    /// cannot forget a known failure.
    #[test]
    fn a_failing_test_stays_selected_until_it_passes_and_survives_persistence() {
        let mut g = DependencyGraph::new();
        g.record_coverage("test_a", &["foo.py".to_string()]);
        g.record_coverage("test_b", &["bar.py".to_string()]);
        g.record_verdict("test_a", false);

        // No changed files at all: the standing failure is still selected.
        let none_changed = g.impacted_tests(&[]);
        assert_eq!(none_changed.test_ids, vec!["test_a".to_string()]);
        assert!(none_changed.fallback_reason.is_none());

        // An unrelated file's change selects its own tests PLUS the failure.
        let unrelated = g.impacted_tests(&["bar.py".to_string()]);
        assert_eq!(
            unrelated.test_ids,
            vec!["test_a".to_string(), "test_b".to_string()]
        );

        // Restart: the failure must not be forgotten.
        let mut reloaded = DependencyGraph::from_json(&g.to_json()).unwrap();
        assert_eq!(
            reloaded.impacted_tests(&[]).test_ids,
            vec!["test_a".to_string()]
        );

        // A real pass clears it; nothing is selected for no changes again.
        reloaded.record_verdict("test_a", true);
        assert!(reloaded.impacted_tests(&[]).test_ids.is_empty());

        // A failing test that gets DELETED must not haunt selections forever.
        let mut g2 = DependencyGraph::new();
        g2.record_coverage("test_gone", &["foo.py".to_string()]);
        g2.record_verdict("test_gone", false);
        g2.prune_test("test_gone");
        assert!(g2.impacted_tests(&[]).test_ids.is_empty());
    }
}
