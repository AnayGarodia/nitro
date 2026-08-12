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
            self.file_to_tests.entry(file.clone()).or_default().insert(test_id.to_string());
        }
    }

    pub fn known_files(&self) -> HashSet<String> {
        self.known_files.clone()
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
            return SelectionResult { test_ids: vec![], fallback_reason: None };
        }

        let unknown: Vec<&String> = changed_files.iter().filter(|f| !self.known_files.contains(*f)).collect();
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
        SelectionResult { test_ids: ids, fallback_reason: None }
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
        g.record_coverage("test_a", &["src/foo.py".to_string(), "src/shared.py".to_string()]);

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
        assert!(result.fallback_reason.is_some(), "must explain why it fell back to running everything");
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
        g.record_coverage("test_a", &["src/foo.py".to_string(), "src/shared.py".to_string()]);
        g.record_coverage("test_b", &["src/bar.py".to_string()]);

        let mut known: Vec<String> = g.known_files().into_iter().collect();
        known.sort();
        assert_eq!(known, vec!["src/bar.py".to_string(), "src/foo.py".to_string(), "src/shared.py".to_string()]);
    }
}
