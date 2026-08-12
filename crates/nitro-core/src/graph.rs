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

use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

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

    /// Records that `test_id` covers each file in `touched_files`. Coverage
    /// accumulates across calls -- calling this again for the same test_id
    /// adds to its known coverage rather than replacing it, so a test's
    /// history of what it has ever touched is never lost.
    pub fn record_coverage(&mut self, test_id: &str, touched_files: &[String]) {
        self.all_tests.insert(test_id.to_string());
        for file in touched_files {
            self.known_files.insert(file.clone());
            self.file_to_tests
                .entry(file.clone())
                .or_default()
                .insert(test_id.to_string());
        }
    }

    pub fn known_files(&self) -> HashSet<String> {
        self.known_files.clone()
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
        self.file_hashes = hashes;
    }

    /// Selects tests impacted by `changed_files`. If every changed file is one the
    /// graph has coverage data for, only the tests covering those files are
    /// selected. If ANY changed file is unknown to the graph -- or the graph has no
    /// data at all -- the safety invariant fires: every known test is selected
    /// instead, and `fallback_reason` explains why. This function must never return
    /// a selection that's a strict subset of what's actually needed; when in doubt
    /// it must over-select, never under-select.
    pub fn impacted_tests(&self, changed_files: &[String]) -> SelectionResult {
        if changed_files.is_empty() {
            return SelectionResult {
                test_ids: vec![],
                fallback_reason: None,
            };
        }

        let unknown: Vec<&String> = changed_files
            .iter()
            .filter(|f| !self.known_files.contains(*f))
            .collect();
        if !unknown.is_empty() {
            let mut ids: Vec<String> = self.all_tests.iter().cloned().collect();
            ids.sort();
            return SelectionResult {
                test_ids: ids,
                fallback_reason: Some(format!(
                    "no coverage data for {} changed file(s) ({}); running all {} known tests to stay safe",
                    unknown.len(),
                    unknown.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", "),
                    self.all_tests.len()
                )),
            };
        }

        let mut selected: HashSet<String> = HashSet::new();
        for file in changed_files {
            if let Some(tests) = self.file_to_tests.get(file) {
                selected.extend(tests.iter().cloned());
            }
        }
        let mut ids: Vec<String> = selected.into_iter().collect();
        ids.sort();
        SelectionResult {
            test_ids: ids,
            fallback_reason: None,
        }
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
        self.all_tests.remove(test_id);
        for tests in self.file_to_tests.values_mut() {
            tests.remove(test_id);
        }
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
