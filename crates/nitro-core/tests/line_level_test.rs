//! The adversarial cases for selecting at region granularity instead of
//! whole-file granularity, each run against BOTH behaviors.
//!
//! Every scenario is evaluated twice, through the two entry points that still
//! exist side by side in the shipped code:
//!
//! - `impacted_tests(files)` -- the pre-fix behavior, which knows only that a
//!   file changed. This is the negative control, and it is not a mock: it is the
//!   exact function the `--base-ref` path still calls today.
//! - `impacted_tests_with_regions(files, Some(..))` -- the fix.
//!
//! So each test states what the old code does, what the new code does, and (for
//! the cases where they differ) proves the difference is the intended one rather
//! than an accident of the fixture.
//!
//! # Deviation from the brief, deliberate and load-bearing
//!
//! The brief specified comparing a test's recorded LINE content hashes as a set,
//! and asked for a scenario asserting that "a line inserted above a line a test
//! depends on" must NOT select that test. That rule is unsound and the scenario
//! as literally written cannot be satisfied without breaking the safety
//! invariant. Given
//!
//!     def alpha(n):
//!         total = n + CONST
//!         return total
//!
//! inserting `total = 0` above `return total` leaves every line the test executed
//! still present in the file, so a line-set comparison reports "nothing changed"
//! for a function that now returns something else. Inserting a statement into a
//! function is the single most ordinary edit an agent makes.
//!
//! The fix therefore compares at the granularity of the top-level BLOCK the
//! executed lines live in (`nitro_core::pyblocks`), which is what pytest-testmon
//! compares too. The insertion scenario splits into three cases, all tested
//! below: inert text above a dependency is still excluded, code inserted into a
//! DIFFERENT block above is still excluded (so position genuinely does not
//! matter, which is what the brief's scenario was protecting), and code inserted
//! into the SAME block is INCLUDED, because it is a real change to the region the
//! test depends on.
//!
//! This mirrors the precedent already set in `graph.rs`, where the brief's
//! literal test for the unknown-file fallback was likewise rejected as
//! contradicting the invariant, with the reasoning recorded next to it.

use nitro_core::graph::DependencyGraph;
use nitro_core::pyblocks;
use std::collections::{HashMap, HashSet};

const FILE: &str = "src/lib.py";
const TEST: &str = "tests/test_lib.py::test_alpha";
const OTHER_TEST: &str = "tests/test_lib.py::test_beta";

/// 1  import os
/// 2
/// 3
/// 4  CONST = 3
/// 5
/// 6
/// 7  def unused_helper(n):
/// 8      return n
/// 9
/// 10
/// 11 def alpha(n):
/// 12     total = n + CONST
/// 13     return total
/// 14
/// 15
/// 16 def beta(n):
/// 17     return n - CONST
///
/// `unused_helper` sits ABOVE `alpha` and nothing covers it, which is what makes
/// "grow a block above a dependency" testable without also changing the file's
/// shape.
const BEFORE: &str = "import os\n\n\nCONST = 3\n\n\ndef unused_helper(n):\n    return n\n\n\ndef alpha(n):\n    total = n + CONST\n    return total\n\n\ndef beta(n):\n    return n - CONST\n";

/// The lines `test_alpha` executed in `src/lib.py`: the body of `alpha` only.
/// The `def` line and the module-level statements run at IMPORT time, which for
/// a normal project is during pytest collection, before any test's coverage
/// context is open -- so they are genuinely not attributed to the test, and this
/// fixture reflects that rather than an idealised version of it.
const ALPHA_LINES: &[u32] = &[12, 13];
const BETA_LINES: &[u32] = &[17];

/// A graph in the state a real run leaves it in: coverage recorded for both
/// tests against `BEFORE`, with the regions each depends on.
fn graph_recorded_against(source: &str) -> DependencyGraph {
    let blocks = pyblocks::analyze(source.as_bytes()).expect("fixture must be scannable");
    let mut graph = DependencyGraph::new();
    for (test, lines) in [(TEST, ALPHA_LINES), (OTHER_TEST, BETA_LINES)] {
        graph.record_coverage(test, &[FILE.to_string()]);
        graph.record_covered_regions(test, FILE, blocks.dependency_for(lines));
    }
    graph
}

/// What the file currently offers, in the shape `select` builds for the daemon.
fn available(source: &str) -> HashMap<String, HashSet<String>> {
    let blocks = pyblocks::analyze(source.as_bytes()).expect("edited fixture must be scannable");
    HashMap::from([(FILE.to_string(), blocks.available_hashes())])
}

/// The two verdicts for one edit: `(pre_fix_selected, post_fix_selected)`.
fn verdicts(graph: &DependencyGraph, after: &str) -> (Vec<String>, Vec<String>) {
    let changed = vec![FILE.to_string()];
    let old = graph.impacted_tests(&changed);
    assert_eq!(old.fallback_reason, None, "fixture must not be a fallback");
    let new = graph.impacted_tests_with_regions(&changed, Some(&available(after)));
    assert_eq!(
        new.fallback_reason, None,
        "the fix must not change fallbacks"
    );
    (old.test_ids, new.test_ids)
}

/// SCENARIO 1 -- the case that dominates every benchmark run this project has
/// recorded: the session simulator's only edit is `\n# nitro-bench-touch-N\n`
/// appended to a random file. No existing line's content changes and the new line
/// is one no test executes, so every test covering the file must be excluded.
#[test]
fn a_trailing_comment_selects_nothing_although_it_used_to_select_everything() {
    let graph = graph_recorded_against(BEFORE);
    let after = format!("{BEFORE}\n# nitro-bench-touch-7\n");
    let (before_fix, after_fix) = verdicts(&graph, &after);

    assert_eq!(
        before_fix,
        vec![TEST.to_string(), OTHER_TEST.to_string()],
        "NEGATIVE CONTROL: without region data an inert touch selects every covering test"
    );
    assert!(
        after_fix.is_empty(),
        "an appended comment reaches nothing either test depends on: {after_fix:?}"
    );
}

/// SCENARIO 2 -- a line a test's coverage genuinely depends on is edited. Proven
/// with a real change to executable code, not a comment.
#[test]
fn editing_a_line_a_test_depends_on_selects_that_test_and_only_that_test() {
    let graph = graph_recorded_against(BEFORE);
    let after = BEFORE.replace("    total = n + CONST", "    total = n * CONST");
    let (before_fix, after_fix) = verdicts(&graph, &after);

    assert_eq!(before_fix.len(), 2);
    assert_eq!(
        after_fix,
        vec![TEST.to_string()],
        "the edited function's test must run; the untouched one need not"
    );
}

/// SCENARIO 3a -- inert text inserted above a dependency. The lines the test
/// executed have all moved down; none of them changed. Position must not matter.
#[test]
fn a_comment_inserted_above_a_dependency_selects_nothing() {
    let graph = graph_recorded_against(BEFORE);
    let after = BEFORE.replace("def alpha(n):", "# explain alpha\ndef alpha(n):");
    let (before_fix, after_fix) = verdicts(&graph, &after);

    assert_eq!(before_fix.len(), 2, "NEGATIVE CONTROL");
    assert!(
        after_fix.is_empty(),
        "a comment above a function changes nothing it does: {after_fix:?}"
    );
}

/// SCENARIO 3b -- REAL CODE inserted above the test's dependency, in a DIFFERENT
/// top-level block. Every line `test_alpha` depends on shifts down by two, and it
/// must still be excluded: this is the property the brief's insertion scenario
/// was protecting, and comparing by content identity rather than by position is
/// what delivers it.
#[test]
fn code_inserted_into_a_different_block_above_a_dependency_selects_nothing() {
    let graph = graph_recorded_against(BEFORE);
    // Two real statements added inside `unused_helper`, which sits above `alpha`.
    // Every line `test_alpha` executed shifts down by two.
    let after = BEFORE.replace(
        "def unused_helper(n):\n    return n",
        "def unused_helper(n):\n    n = n + 1\n    n = n * 2\n    return n",
    );
    assert!(
        after.contains("    n = n * 2"),
        "the edit must have applied"
    );

    let (before_fix, after_fix) = verdicts(&graph, &after);
    assert_eq!(before_fix.len(), 2, "NEGATIVE CONTROL");
    assert!(
        after_fix.is_empty(),
        "real code inserted above every line these tests depend on, in a block \
         neither of them executes, must not select either: {after_fix:?}"
    );
}

/// The conservative counterpart, and the reason a set of block hashes is not
/// enough on its own: ADDING a top-level definition leaves every existing block
/// hash present, so the subset check alone would say "nothing changed" -- while
/// the new `def alpha` shadows the one `test_alpha` calls for everything defined
/// after it. The shape hash makes any added, removed, reordered or re-signatured
/// top-level construct select every test covering the file. Over-selection, in
/// the direction the whole crate leans.
#[test]
fn adding_a_top_level_definition_conservatively_selects_every_covering_test() {
    let graph = graph_recorded_against(BEFORE);
    let after = format!("{BEFORE}\n\ndef alpha(n):\n    return 0\n");
    let (_, after_fix) = verdicts(&graph, &after);
    assert_eq!(
        after_fix,
        vec![TEST.to_string(), OTHER_TEST.to_string()],
        "a new top-level definition can shadow an existing one: {after_fix:?}"
    );
}

/// SCENARIO 3c -- THE DELIBERATE DEVIATION FROM THE BRIEF, and the reason the
/// unit of comparison is a block and not a line.
///
/// A statement is inserted into the middle of `alpha`, above a line the test
/// depends on. Every line the test executed still exists verbatim somewhere in
/// the file, so the brief's literal rule ("all recorded line hashes still
/// present => unchanged") would EXCLUDE this test -- while `alpha` now returns a
/// different value. That is silent under-selection, the one outcome this project
/// exists to prevent, so the test must be INCLUDED.
#[test]
fn code_inserted_into_the_same_block_above_a_dependency_must_select_the_test() {
    let graph = graph_recorded_against(BEFORE);
    let after = BEFORE.replace("    return total", "    total = 0\n    return total");

    // The premise the brief's rule would have relied on, made explicit: nothing
    // the test executed has disappeared from the file.
    for line in ["    total = n + CONST", "    return total"] {
        assert!(after.contains(line));
    }

    let (_, after_fix) = verdicts(&graph, &after);
    assert!(
        after_fix.contains(&TEST.to_string()),
        "the function this test executes now does something else -- it MUST run: {after_fix:?}"
    );
}

/// SCENARIO 4 -- a line the test depends on is deleted outright. The absence
/// case, distinct from the modification case above.
#[test]
fn deleting_a_line_a_test_depends_on_selects_that_test() {
    let graph = graph_recorded_against(BEFORE);
    let after = BEFORE.replace(
        "    total = n + CONST\n    return total",
        "    return n + CONST",
    );
    let (_, after_fix) = verdicts(&graph, &after);
    assert!(after_fix.contains(&TEST.to_string()));
}

/// SCENARIO 5, part one -- duplicate content WITHIN a block is a non-question:
/// the block hash covers the block's whole text in order, so two identical lines
/// inside one function are simply two lines of that function, and removing one
/// changes the hash.
#[test]
fn duplicate_lines_inside_one_block_are_covered_by_that_blocks_hash() {
    let source = "def alpha(n):\n    n = n + 1\n    n = n + 1\n    return n\n";
    let graph = {
        let blocks = pyblocks::analyze(source.as_bytes()).unwrap();
        let mut g = DependencyGraph::new();
        g.record_coverage(TEST, &[FILE.to_string()]);
        g.record_covered_regions(TEST, FILE, blocks.dependency_for(&[2, 3, 4]));
        g
    };
    let deduped = "def alpha(n):\n    n = n + 1\n    return n\n";
    let selected = graph
        .impacted_tests_with_regions(&[FILE.to_string()], Some(&available(deduped)))
        .test_ids;
    assert_eq!(
        selected,
        vec![TEST.to_string()],
        "dropping one of two identical statements changes what the function does"
    );
}

/// SCENARIO 5, part two -- duplicate content ACROSS blocks, which is where set
/// semantics genuinely could go wrong. Two byte-identical module-level statements
/// hash to one value, so deleting one leaves that value still present and the
/// subset check still passes. The ordered SHAPE hash is what makes the deletion
/// visible.
///
/// A set (not a multiset) is the right structure for the block hashes themselves:
/// blocks are matched by content identity, and "is this exact content still in
/// the file" is a set question -- a multiset would additionally re-select every
/// test in a file merely because some unrelated duplicate was de-duplicated. The
/// counting that a multiset would have provided is supplied by the shape hash
/// instead, which walks the headers in order and therefore sees one occurrence
/// differently from two.
#[test]
fn deleting_one_of_two_identical_module_level_statements_still_selects() {
    let source = "COUNTER = 0\nCOUNTER += 1\nCOUNTER += 1\n\n\ndef alpha():\n    return COUNTER\n";
    let graph = {
        let blocks = pyblocks::analyze(source.as_bytes()).unwrap();
        let mut g = DependencyGraph::new();
        g.record_coverage(TEST, &[FILE.to_string()]);
        g.record_covered_regions(TEST, FILE, blocks.dependency_for(&[7]));
        g
    };
    let deduped = "COUNTER = 0\nCOUNTER += 1\n\n\ndef alpha():\n    return COUNTER\n";

    let before_blocks = pyblocks::analyze(source.as_bytes()).unwrap();
    let after_available = pyblocks::analyze(deduped.as_bytes())
        .unwrap()
        .available_hashes();
    assert!(
        before_blocks
            .blocks
            .iter()
            .all(|b| after_available.contains(&b.hash)),
        "the premise: every block hash survives the deletion, so a set comparison alone would say 'unchanged'"
    );

    let selected = graph
        .impacted_tests_with_regions(&[FILE.to_string()], Some(&available(deduped)))
        .test_ids;
    assert_eq!(
        selected,
        vec![TEST.to_string()],
        "one increment is not two -- the shape hash must catch this"
    );
}

/// SCENARIO 6 -- a file nitro has NO coverage for at all: the collection-time-only
/// case (`__init__.py`, `_version.py`, `constants.py`), which this fix explicitly
/// does not address. It must still take the unknown-file safety fallback, with
/// the same reason string, whether or not region data is supplied.
#[test]
fn a_file_with_no_coverage_at_all_still_takes_the_unknown_file_fallback() {
    let graph = graph_recorded_against(BEFORE);
    let changed = vec!["src/__init__.py".to_string()];
    let init_source = "from .lib import alpha\n";
    let regions = HashMap::from([(
        "src/__init__.py".to_string(),
        pyblocks::analyze(init_source.as_bytes())
            .unwrap()
            .available_hashes(),
    )]);

    let old = graph.impacted_tests(&changed);
    let new = graph.impacted_tests_with_regions(&changed, Some(&regions));

    assert!(old.fallback_reason.is_some());
    assert_eq!(
        new.fallback_reason, old.fallback_reason,
        "the fallback path must be byte-for-byte what it was"
    );
    assert_eq!(new.test_ids, old.test_ids);
    assert_eq!(
        new.test_ids,
        vec![TEST.to_string(), OTHER_TEST.to_string()],
        "every known test runs"
    );
}

/// A changed file the graph HAS coverage for but has no region data about -- a
/// non-Python file, a Python file the scanner refused to parse, or a graph
/// written before this feature existed -- must behave exactly as it did before.
#[test]
fn a_covered_file_with_no_region_data_selects_every_test_covering_it() {
    let mut graph = DependencyGraph::new();
    graph.record_coverage(TEST, &["data/fixtures.json".to_string()]);
    graph.record_coverage(OTHER_TEST, &["data/fixtures.json".to_string()]);

    let changed = vec!["data/fixtures.json".to_string()];
    let empty: HashMap<String, HashSet<String>> = HashMap::new();
    let selected = graph
        .impacted_tests_with_regions(&changed, Some(&empty))
        .test_ids;
    assert_eq!(
        selected,
        vec![TEST.to_string(), OTHER_TEST.to_string()],
        "no information about a file must mean 'run everything covering it'"
    );
}

/// A test whose recorded regions came from a file that has since been REPLACED
/// wholesale keeps running: none of its recorded hashes are present any more.
/// The direction that matters is that stale data over-selects rather than
/// under-selects.
#[test]
fn a_wholesale_rewrite_selects_everything_covering_the_file() {
    let graph = graph_recorded_against(BEFORE);
    let after = "def something_else():\n    return 1\n";
    let (_, after_fix) = verdicts(&graph, after);
    assert_eq!(after_fix.len(), 2);
}

/// Pruning a test must take its region records with it, or a later test that
/// reuses the ID (same name, different body) would inherit a dependency record
/// describing code that no longer exists.
#[test]
fn pruning_a_test_forgets_its_recorded_regions() {
    let mut graph = graph_recorded_against(BEFORE);
    graph.prune_test(TEST);
    graph.record_coverage(TEST, &[FILE.to_string()]);

    // Unchanged file, so the surviving test's regions still match -- but the
    // resurrected ID has no region record and must be selected.
    let selected = graph
        .impacted_tests_with_regions(&[FILE.to_string()], Some(&available(BEFORE)))
        .test_ids;
    assert_eq!(selected, vec![TEST.to_string()]);
}

/// Region records must survive a daemon restart with the rest of the graph, or
/// the first run after every restart would re-select everything.
#[test]
fn region_records_round_trip_through_json() {
    let graph = graph_recorded_against(BEFORE);
    let reloaded = DependencyGraph::from_json(&graph.to_json()).unwrap();
    let after = format!("{BEFORE}\n# touched\n");
    let selected = reloaded
        .impacted_tests_with_regions(&[FILE.to_string()], Some(&available(&after)))
        .test_ids;
    assert!(selected.is_empty(), "{selected:?}");
}

/// A `.nitro/graph.json` written before this feature existed must still load, and
/// must behave exactly as it did then: every test covering a changed file runs,
/// until a real run refills the region records.
#[test]
fn a_graph_json_written_before_region_records_existed_still_loads() {
    let legacy = r#"{"file_to_tests":{"src/lib.py":["tests/test_lib.py::test_alpha"]},"all_tests":["tests/test_lib.py::test_alpha"],"known_files":["src/lib.py"],"file_hashes":{"src/lib.py":"h"}}"#;
    let graph = DependencyGraph::from_json(legacy).expect("a pre-feature graph.json must load");
    let after = format!("{BEFORE}\n# touched\n");
    let selected = graph
        .impacted_tests_with_regions(&[FILE.to_string()], Some(&available(&after)))
        .test_ids;
    assert_eq!(
        selected,
        vec![TEST.to_string()],
        "an upgraded graph over-selects once and then settles"
    );
}

// --- class-level code: the under-selection bug found in review ---
//
// A class BODY runs at class-definition time, i.e. at import, i.e. during pytest
// collection. No test is ever attributed those lines. When a class was one
// definition block, that made class-level code depend on NOTHING: not on its own
// block (no test covers it) and not on the preamble (definition blocks are
// excluded from it by construction). A class constant, an `Enum` member or a
// `dataclass` field default could change and select zero tests -- silent green.
//
// Reproduced end to end by the reviewer against a real worker: `MAX_RETRIES = 3
// -> 99` gave "0 selected, 0 passed" while real pytest gave
// `FAILED test_lib.py::test_fetch - assert 99 == 3`.
//
// These three tests are the regression guard. Each models the shape that makes
// the bug reachable: a test that reads a class attribute from OUTSIDE the class
// (so it executes no line inside the class body) while still covering the file.
// Run against `pyblocks.rs` as of 0c0be0b they all fail with an empty selection;
// they pass once class bodies are split.

/// A test's coverage of a file that defines a class, where the test only ever
/// executes lines OUTSIDE the class body -- the shape that makes class-level code
/// invisible.
fn class_fixture(source: &str, covered_lines: &[u32]) -> DependencyGraph {
    let blocks = pyblocks::analyze(source.as_bytes()).expect("fixture must be scannable");
    let mut graph = DependencyGraph::new();
    graph.record_coverage(TEST, &[FILE.to_string()]);
    graph.record_covered_regions(TEST, FILE, blocks.dependency_for(covered_lines));
    graph
}

fn selected_after(graph: &DependencyGraph, after: &str) -> Vec<String> {
    graph
        .impacted_tests_with_regions(&[FILE.to_string()], Some(&available(after)))
        .test_ids
}

/// 1  class Client:
/// 2      MAX_RETRIES = 3
/// 3
/// 4      def fetch(self):
/// 5          return "data"
/// 6
/// 7
/// 8  def default_retries():
/// 9      return Client.MAX_RETRIES
const WITH_CLASS_CONSTANT: &str = "class Client:\n    MAX_RETRIES = 3\n\n    def fetch(self):\n        return \"data\"\n\n\ndef default_retries():\n    return Client.MAX_RETRIES\n";

#[test]
fn changing_a_class_constant_selects_the_test_that_reads_it() {
    // The test calls `default_retries()`, which READS the class attribute without
    // executing any line inside the class body.
    let graph = class_fixture(WITH_CLASS_CONSTANT, &[9]);

    let unchanged = selected_after(&graph, WITH_CLASS_CONSTANT);
    assert!(
        unchanged.is_empty(),
        "sanity: an unchanged file selects nothing"
    );

    let edited = WITH_CLASS_CONSTANT.replace("MAX_RETRIES = 3", "MAX_RETRIES = 99");
    assert_eq!(
        selected_after(&graph, &edited),
        vec![TEST.to_string()],
        "a class constant the test's code reads must select it -- this returned an \
         empty selection before class bodies were split"
    );
    // The method the test never calls is still not a dependency: correctness here
    // did not cost the precision the whole change exists for.
    let method_edited =
        WITH_CLASS_CONSTANT.replace("        return \"data\"", "        return \"other\"");
    assert!(
        selected_after(&graph, &method_edited).is_empty(),
        "an unrelated method body must still select nothing"
    );
}

/// 1  from enum import Enum
/// 2
/// 3
/// 4  class Color(Enum):
/// 5      RED = "red"
/// 6      BLUE = "blue"
/// 7
/// 8
/// 9  def favourite():
/// 10     return Color.RED.value
const WITH_ENUM: &str = "from enum import Enum\n\n\nclass Color(Enum):\n    RED = \"red\"\n    BLUE = \"blue\"\n\n\ndef favourite():\n    return Color.RED.value\n";

#[test]
fn changing_an_enum_member_selects_the_test_that_reads_it() {
    let graph = class_fixture(WITH_ENUM, &[10]);
    assert!(selected_after(&graph, WITH_ENUM).is_empty(), "sanity");

    let edited = WITH_ENUM.replace("RED = \"red\"", "RED = \"crimson\"");
    assert_eq!(
        selected_after(&graph, &edited),
        vec![TEST.to_string()],
        "an Enum member is class-level code and must be depended on"
    );
}

/// 1  from dataclasses import dataclass
/// 2
/// 3
/// 4  @dataclass
/// 5  class Config:
/// 6      timeout: int = 30
/// 7
/// 8
/// 9  def build():
/// 10     return Config()
const WITH_DATACLASS: &str = "from dataclasses import dataclass\n\n\n@dataclass\nclass Config:\n    timeout: int = 30\n\n\ndef build():\n    return Config()\n";

#[test]
fn changing_a_dataclass_field_default_selects_the_test_that_builds_it() {
    let graph = class_fixture(WITH_DATACLASS, &[10]);
    assert!(selected_after(&graph, WITH_DATACLASS).is_empty(), "sanity");

    let edited = WITH_DATACLASS.replace("timeout: int = 30", "timeout: int = 90");
    assert_eq!(
        selected_after(&graph, &edited),
        vec![TEST.to_string()],
        "a dataclass field default is class-level code and must be depended on"
    );
}

/// The counterpart precision check, so the fix above is not just "make everything
/// depend on the whole class again": a test that executes ONE method must not be
/// selected when a SIBLING method changes.
#[test]
fn a_test_covering_one_method_is_not_selected_when_a_sibling_method_changes() {
    let source = "class Service:\n    def alpha(self):\n        return 1\n\n    def beta(self):\n        return 2\n";
    let graph = class_fixture(source, &[3]);

    let beta_edited = source.replace("        return 2", "        return 22");
    assert!(
        selected_after(&graph, &beta_edited).is_empty(),
        "editing beta must not select a test that only ever ran alpha"
    );

    let alpha_edited = source.replace("        return 1", "        return 11");
    assert_eq!(
        selected_after(&graph, &alpha_edited),
        vec![TEST.to_string()]
    );
}
