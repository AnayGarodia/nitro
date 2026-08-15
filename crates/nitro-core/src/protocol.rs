// Shared IPC message types for daemon<->worker and cli<->daemon communication

use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// One test's coverage of one run: covered file path -> executed line numbers.
///
/// Paths are relative to the project directory when they live under it, and left
/// absolute when they do not -- the worker's `_relativize` decides, and the daemon
/// relies on that split (an absolute key can never match a scanned file, so such a
/// dependency can never be declared unchanged).
pub type CoveredLines = HashMap<String, Vec<u32>>;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TestResult {
    pub id: String,
    pub passed: bool,
    pub duration_ms: u64,
    pub failure_detail: Option<String>,
    /// Set by the DAEMON's flake quarantine, never by the worker: this test
    /// failed in the run and then passed when retried alone in a fresh
    /// process. `passed` is flipped true when this is set -- the pass is
    /// real, the label keeps it distinguishable -- but the result is barred
    /// from the pass cache (a test observed to flake on this content could
    /// flake again, and a cached pass would report it without running).
    #[serde(default)]
    pub flaky: bool,
    /// Set by the DAEMON, never by the worker: this test's failure had
    /// already been SHOWN to the client before the current change (see
    /// `DependencyGraph::reported_failing` -- what the client has been told,
    /// not merely what the daemon knows; a failure a background pre-run
    /// discovered but never surfaced is still NEW here). The distinction an
    /// agent needs from a failure report is "did I just break this or was it
    /// broken when I got here", and this is the second half of that answer.
    #[serde(default)]
    pub previously_failing: bool,
    /// Daemon-internal only, never serialized: was this test in the graph's
    /// `failing_tests` set before this run's verdicts were recorded -- i.e.
    /// did the DAEMON already know it was failing, whether or not any client
    /// had been shown it. The trust ledger keys off this (a `--all` run whose
    /// failures were all already daemon-known has confirmed selection, even
    /// if a client never asked in between), while `previously_failing` above
    /// carries the client-facing label. Splitting them is what lets a
    /// background-discovered failure read as NEW to the agent without
    /// blocking the ledger.
    #[serde(skip)]
    pub known_failing_before: bool,
    /// Set by the DAEMON, never by the worker: for a NEW failure, the places
    /// this run's edit touched that the failing test actually executed through
    /// -- `"file.py::function_name"` for an edited/new `def` the test ran,
    /// `"file.py (module-level code)"` when the change was outside any single
    /// function, bare `"file.py"` when nothing finer can be said. Empty when
    /// attribution has nothing confident to say (no scan, test was already
    /// failing, or its failure predates any recorded dependencies). Best-effort
    /// context for the agent, never an input to selection or caching.
    #[serde(default)]
    pub suspect_changes: Vec<String>,
    /// Set by the DAEMON for a NEW failure: this test is in the pass cache
    /// for EXACTLY the pre-edit content of every one of its dependencies --
    /// i.e. reverting this run's changes provably returns it to a state it
    /// has been observed to pass in. The strongest attribution the daemon can
    /// make without running anything: not "your edit is near this failure"
    /// but "undoing your edit fixes it". False means "no proof", never
    /// "reverting won't help" -- the pass cache is bounded and a first-ever
    /// run has no pre-edit passes to point at.
    #[serde(default)]
    pub reverting_would_fix: bool,
    /// The same cached-pass evidence as `reverting_would_fix`, on a run that
    /// scanned the tree and found NOTHING changed: this test is failing on
    /// content it has already been observed to pass on. No edit to revert,
    /// so no revert claim -- what this points at is test-order dependence
    /// (the test passes in one arrangement and fails in another), which
    /// `nitro bisect-order <id>` can name. Mutually exclusive with
    /// `reverting_would_fix` by construction.
    #[serde(default)]
    pub passed_on_this_content: bool,
    /// Set by the DAEMON when this failure's detail was byte-duplicate of
    /// another failure in the same run (identical normalized traceback
    /// tail): names the representative test whose `failure_detail` carries
    /// the one full copy; this result's own detail is dropped as redundant.
    /// The verdict is untouched -- the test still failed, is still counted
    /// and named -- only the repeated bytes go. Motivated by a 61-identical-
    /// traceback payload on a real repo.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub same_failure_as: Option<String>,
    /// True only when the test really ran its body to a verdict. False for a test
    /// that was collected but never executed -- a `skip`, a `skipif`, an
    /// `importorskip`, an `xfail`. The worker reports such a test with
    /// `passed: true` (nothing failed), and for the run summary that is the right
    /// answer, but it is NOT evidence that the test passes on this content.
    ///
    /// The result cache needs that distinction: caching a skip as a confirmed pass
    /// would mean a test that starts running again -- because an optional dependency
    /// got installed, or an environment variable changed, neither of which a content
    /// hash can see -- would be reported as passing from cache without ever having
    /// executed. A skipped test's recorded coverage is also just its import lines, so
    /// its dependency set does not describe what it really depends on either.
    ///
    /// Phrased positively, and defaulting to FALSE on deserialize, so that a response
    /// from an older worker that doesn't send this field reads as "not known to have
    /// executed" and is simply never cached. The mismatch costs speed, never safety.
    #[serde(default)]
    pub executed: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum WorkerCommand {
    RunTests {
        test_ids: Option<Vec<String>>,
        /// Ask the worker to DISCOVER what a `test_ids: None` run would execute,
        /// instead of executing it: one whole-suite `pytest --collect-only` pass
        /// with no explicit targets, answered with `collected_test_ids`.
        ///
        /// Only ever sent alongside `test_ids: None`, and that pairing is what
        /// makes this safe to add to an existing command rather than as a new
        /// one. A worker predating this field ignores it and runs the whole
        /// suite -- which is exactly the sequential fallback the caller was
        /// asking about, so an old worker answers the probe by simply doing the
        /// work, and the caller (see `nitrod::pool::classify_probe`) recognises
        /// that from the absent `collected_test_ids` and returns it as the run's
        /// result. A separate `cmd` value would instead have gone unanswered by
        /// an old worker -- no reply line at all -- hanging every fallback run
        /// until the daemon's 120s timeout fired and evicted the pool.
        ///
        /// Defaults to `false` on deserialize so a command from an older daemon,
        /// which never sends this field, still parses as an ordinary run.
        #[serde(default)]
        collect_only: bool,
        /// Extra runner arguments appended to the pytest invocation (today:
        /// a `-k` expression from a targeted `nitro run`). Same
        /// ride-on-run_tests reasoning as `collect_only`: an old worker
        /// ignores the field and runs the ids unfiltered, which is a
        /// superset of the ask -- more tests, never fewer. Defaults empty.
        #[serde(default)]
        extra_args: Vec<String>,
    },
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WorkerResponse {
    pub results: Vec<TestResult>,
    /// test ID -> covered file -> the line numbers that test executed in it,
    /// ascending. Line numbers are relative to the file's content AS THE TEST RAN
    /// IT, which is the content of the pre-run working-tree scan.
    ///
    /// This carries line numbers rather than only a file list because whole-file
    /// granularity is what made nitro re-run every test covering a file for a
    /// change as inert as an appended comment. What the daemon does with the
    /// numbers -- resolving them to the top-level blocks they fall in, so that a
    /// change can be compared against the region a test actually depends on --
    /// lives in `nitro_core::pyblocks`; nothing here interprets them.
    ///
    /// A file whose per-test line data is absent or unusable degrades to exactly
    /// the old behavior (every test covering it is selected), so an empty line
    /// list costs speed and never safety.
    pub coverage: HashMap<String, CoveredLines>,
    /// Covered file -> the line numbers that executed with NO test context open,
    /// i.e. during collection and import.
    ///
    /// Import-time code belongs to no test by construction -- it runs before any
    /// test's coverage context is open -- so per-test coverage alone can never
    /// account for it. A function called by a module-level assignment, a class
    /// body, or a decorator runs exactly there, and without this nothing in the
    /// graph depends on it: changing it selected no tests while real pytest
    /// failed.
    ///
    /// Deliberately NOT `#[serde(default)]`. Every other optional field on this
    /// struct defaults toward "know less, run more", but an absent import map
    /// would default toward running LESS -- it would silently reinstate exactly
    /// the under-selection this field exists to close. A worker too old to send it
    /// must fail the parse instead, which `WarmWorker::recv_response` reports as a
    /// version mismatch.
    pub import_coverage: CoveredLines,
    /// Set when pytest could not complete a normal run at all -- e.g. a genuine
    /// `SyntaxError` in a file under test, or a requested test ID that no longer
    /// exists -- rather than a test simply failing. Distinguishes "ran zero tests
    /// because nothing was requested" from "tried to run tests and couldn't even
    /// collect them," which `results` being empty alone cannot express. Defaults to
    /// `None` on deserialize so older worker responses without this field still
    /// parse.
    #[serde(default)]
    pub error: Option<String>,
    /// Test IDs from the request that the worker empirically confirmed no
    /// longer exist in the codebase. Each one is established by its own solo
    /// `pytest --collect-only <that id>` pass during stale-ID recovery -- see
    /// `nitro_worker`'s `_check_single_id` -- NOT a guess, NOT a diff against
    /// some broader collection, and NOT a parse of pytest's human-readable
    /// error text. An ID only lands here on positive evidence that pytest
    /// genuinely reached and completed a collection phase and looked inside
    /// the ID's own file (or that the file is verifiably gone from disk);
    /// anything that merely fails to prove the ID is gone -- a broken
    /// `conftest.py`, a `SyntaxError`, a collection that never started --
    /// stays out of this list and surfaces as `error` instead. That asymmetry
    /// is deliberate and load-bearing: a wrong entry here means a real test
    /// silently stops being selected, so this list must never be a fallback
    /// for uncertainty. Always empty unless that recovery path actually ran
    /// and confirmed some. The daemon uses this to prune those IDs from the
    /// persisted `DependencyGraph` (see `DependencyGraph::prune_test`) so a
    /// deleted/renamed test heals durably instead of hard-erroring forever.
    /// Defaults to an empty `Vec` on deserialize so older worker responses
    /// without this field still parse.
    #[serde(default)]
    pub missing_test_ids: Vec<String>,
    /// The answer to a `collect_only` probe: every test ID a `test_ids: None`
    /// run would execute right now, discovered live by one whole-suite
    /// `pytest --collect-only` with no explicit targets.
    ///
    /// Three states, and they are not interchangeable:
    ///
    /// - `Some(ids)` with `error: None` -- a trustworthy list. It is read off
    ///   `session.items` at `pytest_collection_finish`, i.e. after every
    ///   `pytest_collection_modifyitems` implementation has had its say, so it is
    ///   post-deselection and post-reordering: exactly the item list the run loop
    ///   would have been handed.
    /// - `Some(_)` with `error: Some(..)` -- the collection pass ran but its
    ///   result cannot be trusted (a failed collect report, a session that never
    ///   started or never finished collecting, a non-clean exit code, an exception
    ///   out of `pytest.main`). The caller must NOT partition on it.
    /// - `None` -- this response did not come from a `collect_only` probe at all.
    ///   That is the ordinary case for every normal run, and also how a worker
    ///   predating the probe identifies itself: it ignored `collect_only`, ran the
    ///   whole suite, and this is that run's real result.
    ///
    /// Defaults to `None` on deserialize, which is what makes the last case work.
    #[serde(default)]
    pub collected_test_ids: Option<Vec<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ClientRequest {
    Run {
        project_path: String,
        base_ref: Option<String>,
        verbose: bool,
        /// Explicit test targets (file paths or node ids) from the caller.
        /// Non-empty switches the daemon into TARGETED mode: run exactly
        /// this subset on the warm pool, skip selection, and -- critically --
        /// do NOT advance the change-detection baseline (see
        /// `run::apply_run_result`'s `advance_baseline` doc for why that is
        /// the safety hinge). From the agent behavior study: agents' first
        /// runs almost always carry their own targeting, and discarding it
        /// forced them to choose between their hypothesis and warm speed.
        #[serde(default)]
        targets: Vec<String>,
        /// Extra runner arguments to pass through (today: pytest's `-k`
        /// expression). Same targeted-mode semantics as `targets`.
        #[serde(default)]
        extra_args: Vec<String>,
        /// Run the ENTIRE suite regardless of what changed -- the
        /// end-of-task confirmation step every observed agent performs, and
        /// the trust ledger's input: a clean-tree full run whose failures
        /// are all already known is positive evidence selection has not
        /// been skipping anything.
        #[serde(default)]
        run_all: bool,
        /// pytest's `-x` (stop at the first failure), as an EXECUTION
        /// modifier -- deliberately NOT part of `extra_args`, because it must
        /// not switch the run into targeted mode: `nitro run -x` still runs
        /// the diff-based selection, just stopped early. The daemon appends
        /// `-x` at dispatch time and refuses to advance the baseline if the
        /// run actually stopped early (tests after the stop never ran, so
        /// the tree has not been fully reacted to).
        #[serde(default)]
        exit_first: bool,
    },
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RunSummary {
    pub selected: usize,
    pub total: usize,
    pub passed: usize,
    pub failed: usize,
    pub failures: Vec<TestResult>,
    /// Set when the run fell back to "run everything" because the graph couldn't
    /// establish confident coverage -- surfaced to the user/agent so a fallback
    /// run is never silently indistinguishable from a normal selective run.
    pub fallback_reason: Option<String>,
    /// How many of the `selected` tests were reported from the result cache instead
    /// of being executed: their dependency files are byte-identical to a state in
    /// which they have already been observed to pass.
    ///
    /// They are counted in `selected` and in `passed`, because from the caller's
    /// point of view the answer is the same answer. This field exists so that
    /// "ran and passed" and "already known to pass on exactly this content" are
    /// still distinguishable -- a tool that silently reports results it did not
    /// produce is a tool nobody can debug.
    #[serde(default)]
    pub cached: usize,
    /// Tests that failed in this run and passed on a fresh-process retry --
    /// counted in `passed`, named here so an agent never burns a session
    /// chasing a failure the suite itself cannot reproduce.
    #[serde(default)]
    pub flaky_test_ids: Vec<String>,
    /// The IDs behind `cached`, for `--verbose` output. Empty when `cached` is 0.
    #[serde(default)]
    pub cached_test_ids: Vec<String>,
    /// Set only on a `nitro run --all` result: how many full verified runs this
    /// project has now accumulated (see `DependencyGraph::verified_full_runs`).
    /// The trust ledger -- each count is one full-suite run whose failures were
    /// all already known, i.e. one direct confirmation that selective runs have
    /// not been hiding a failure.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verified_full_runs: Option<u64>,
    /// Set only when a `--all` run surfaces a failure that (a) was not already
    /// known AND (b) plain selective `nitro run` would NOT have selected -- the
    /// one signature that means selection itself missed something. A new failure
    /// that selection would have caught anyway is just a failing edit and does
    /// not set this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selection_alarm: Option<String>,
    /// Set only on a targeted run (`nitro run <targets>`): targets the agent
    /// named that the worker confirmed do not exist (a typo'd path, a renamed
    /// test). Never set for graph-internal stale IDs on plain runs -- those
    /// self-heal silently, which is right for ids nitro chose itself but wrong
    /// for ones a person just typed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub missing_targets: Vec<String>,
    /// On a selective run: the changed files the selection was computed FROM
    /// -- the answer to "why were these tests selected", which headless-agent
    /// feedback asked for in two of three sessions. Exactly the list
    /// `nitrod::run::select` used (same hash diff, same inert filter), so the
    /// explanation cannot drift from the selection. Empty on fallback runs
    /// (the fallback reason already names its cause), targeted runs (the
    /// caller chose the tests), and `--all`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub changed_files: Vec<String>,
    /// True when this response was NOT produced by the request that received
    /// it: a speculative pre-run executed these exact tests in the background
    /// when the tree last changed, and the request was answered from that
    /// completed run on an exact whole-tree fingerprint match. The results
    /// are real and describe exactly this content -- but a full-suite run
    /// "finishing" in 0.1s without this label reads as physically impossible
    /// and was called a lie by a blind evaluation session. Labeling it turns
    /// the same moment into the feature working as designed.
    #[serde(default)]
    pub speculative: bool,
    /// Daemon-internal only, never serialized: the IDs of the tests this run
    /// actually EXECUTED (verdict produced by running, not served from
    /// cache). Exists for one consumer -- `nitrod::watch`'s targeted-subset
    /// claim, which must verify that every requested target was really
    /// executed by a stored speculative run before serving a filtered view
    /// of it. Skipped in serde so the wire format and graph.json stay
    /// unchanged; a deserialized summary simply has it empty, which reads as
    /// "nothing verifiable" and correctly refuses every targeted claim.
    #[serde(skip)]
    pub executed_test_ids: Vec<String>,
    /// Wall-clock milliseconds this daemon has saved its callers so far this
    /// session (daemon lifetime), and how many plain selective runs it
    /// counted. Per run: (recorded full-suite duration) minus (time this
    /// request actually took), clamped at zero. Honest by construction in
    /// both directions -- the baseline is the SUM OF RECORDED per-test
    /// durations, which excludes pytest's own startup/collection cost, so it
    /// UNDERSTATES what a real full run costs; and it is only computed at
    /// all when >=90% of known tests have a recorded duration, so a
    /// half-measured suite never manufactures savings. Targeted, --all, and
    /// --base-ref runs are never counted (their honest baseline is
    /// unknowable). Zero until the graph has durations.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub session_saved_ms: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub session_runs: u64,
    /// This run's own contribution to `session_saved_ms` -- what lets the
    /// (stateless) CLI decide whether this run is a footer-worthy moment
    /// without tracking anything between invocations.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub session_this_run_saved_ms: u64,
    /// Test IDs whose failure was shown to the client on an earlier run and
    /// that now pass -- verified by a background run (speculative pre-run or
    /// idle verification), not by anything this response itself executed.
    /// Set at the client boundary from `DependencyGraph::reported_failing`.
    /// This is the anti-false-green field: a failure surfaced once must
    /// either stay red in later responses or be ANNOUNCED resolved here --
    /// a silent "0 selected, 0 failed" after a red run is the exact trust
    /// failure a blind evaluation confirmed against a real repo.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub background_resolved: Vec<String>,
    /// Set on a plain run that selected nothing, when a background run has
    /// completed since the last client contact: what that background run
    /// already did. "0 selected" right after a real edit is correct -- a
    /// bare run measures change since nitro LAST REACTED, and the background
    /// run reacted -- but without this context it reads as nitro ignoring
    /// the edit. Cleared one-shot at the boundary either way.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub background_note: Option<BackgroundRunNote>,
}

/// What one background run (speculative pre-run or idle verification) did,
/// for the "you asked about a tree nitro already reacted to" explanations --
/// see `RunSummary::background_note` and `DependencyGraph::last_background_run`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct BackgroundRunNote {
    /// The changed files that drove the background run's selection. Empty on
    /// an idle full-suite verification (nothing changed; that's the point).
    #[serde(default)]
    pub changed_files: Vec<String>,
    pub selected: usize,
    pub failed: usize,
    /// True when the background run was an idle full-suite verification
    /// rather than an edit-driven pre-run.
    #[serde(default)]
    pub run_all: bool,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
// RunSummary has grown well past Error's size, which clippy flags. Boxing it
// would touch every construction and match site in three crates for a type
// that exists a handful of times per REQUEST (never in a hot loop or a
// long-lived collection -- the one long-lived holder, watch::Slot, already
// boxes it). Accepted as-is.
#[allow(clippy::large_enum_variant)]
pub enum ClientResponse {
    RunResult(RunSummary),
    // A newtype variant wrapping a bare `String` (`Error(String)`) cannot be
    // represented under this enum's internally-tagged serde representation
    // (`#[serde(tag = "kind")]`) -- there's nowhere for the "kind" tag to attach
    // alongside a JSON string, and `serde_json::to_string` fails outright at
    // runtime for it (confirmed via `client_response_error_round_trips_through_json`
    // and, before this fix, via a real socket round trip through a live daemon
    // during Task 8's CLI smoke test). A struct-like variant serializes as a JSON
    // object, so the tag can merge in as an extra field, exactly like `RunResult`.
    Error { message: String },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_command_round_trips_through_json() {
        let cmd = WorkerCommand::RunTests {
            test_ids: Some(vec!["test_a".into(), "test_b".into()]),
            collect_only: false,
            extra_args: vec![],
        };
        let json = serde_json::to_string(&cmd).unwrap();
        let back: WorkerCommand = serde_json::from_str(&json).unwrap();
        match back {
            WorkerCommand::RunTests {
                test_ids,
                collect_only,
                ..
            } => {
                assert_eq!(
                    test_ids,
                    Some(vec!["test_a".to_string(), "test_b".to_string()])
                );
                assert!(!collect_only);
            }
        }
    }

    /// A command from a daemon predating the collection probe must still parse,
    /// and must read as an ordinary run -- never as a probe, which would make an
    /// old daemon's plain run silently collect instead of executing.
    #[test]
    fn a_worker_command_without_the_collect_only_field_parses_as_an_ordinary_run() {
        let legacy = r#"{"cmd":"run_tests","test_ids":null}"#;
        let command: WorkerCommand =
            serde_json::from_str(legacy).expect("an older daemon's command must still parse");
        match command {
            WorkerCommand::RunTests { collect_only, .. } => assert!(
                !collect_only,
                "absence of the field must not be read as 'collect only'"
            ),
        }
    }

    /// The three states of `collected_test_ids` have to survive a JSON round trip
    /// distinctly, because `nitrod::pool::classify_probe` routes on exactly that
    /// distinction -- and in particular an absent field must come back as `None`,
    /// which is how a worker predating the probe is recognised.
    #[test]
    fn collected_test_ids_distinguishes_absent_from_empty() {
        // `import_coverage` is present on both fixtures below (required, no
        // default -- see `a_worker_response_omitting_import_coverage_is_rejected`)
        // so this test isolates `collected_test_ids`'s own absent-vs-empty
        // distinction rather than tripping the unrelated required-field check.
        let legacy = r#"{"results":[],"coverage":{},"import_coverage":{}}"#;
        let response: WorkerResponse = serde_json::from_str(legacy).unwrap();
        assert_eq!(
            response.collected_test_ids, None,
            "an older worker's response must not look like an empty collection"
        );

        let empty = r#"{"results":[],"coverage":{},"import_coverage":{},"collected_test_ids":[]}"#;
        let response: WorkerResponse = serde_json::from_str(empty).unwrap();
        assert_eq!(
            response.collected_test_ids,
            Some(vec![]),
            "a genuine empty collection must be distinguishable from no collection at all"
        );
    }

    #[test]
    fn client_response_round_trips_through_json() {
        let resp = ClientResponse::RunResult(RunSummary {
            selected: 3,
            total: 50,
            passed: 3,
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
        });
        let json = serde_json::to_string(&resp).unwrap();
        let back: ClientResponse = serde_json::from_str(&json).unwrap();
        match back {
            ClientResponse::RunResult(s) => {
                assert_eq!(s.selected, 3);
                assert_eq!(s.total, 50);
            }
            ClientResponse::Error { .. } => panic!("expected RunResult"),
        }
    }

    /// A result without the `executed` field must come back NOT known to have
    /// executed, so nothing about it is ever cached. That default is the one that
    /// costs speed rather than safety, which is why `executed` keeps its
    /// `#[serde(default)]` while `import_coverage` deliberately does not: absence
    /// of `executed` means "run it anyway", absence of `import_coverage` would mean
    /// "skip more", and only the first is safe to guess at.
    #[test]
    fn a_result_without_the_executed_field_parses_as_not_known_to_have_executed() {
        let partial = r#"{"results":[{"id":"test_a","passed":true,"duration_ms":3,"failure_detail":null}],"coverage":{},"import_coverage":{}}"#;
        let response: WorkerResponse =
            serde_json::from_str(partial).expect("a response without `executed` must still parse");
        assert!(response.results[0].passed);
        assert!(
            !response.results[0].executed,
            "absence of the field must not be read as 'it executed'"
        );
    }

    /// `coverage` carrying line numbers is a DELIBERATE BREAKING CHANGE to the
    /// worker protocol, pinned here so it is a decision rather than a surprise.
    ///
    /// It is safe to break because nothing external speaks this protocol: it is
    /// internal to a single workspace at version 0.1.0 with no release, and the
    /// daemon and the worker it spawns always ship together. A compatibility shim
    /// would have been worse than useless -- the old shape carries no line numbers
    /// at all, so accepting it would mean silently running with the feature off.
    ///
    /// The failure mode when versions really do skew (a stale editable install of
    /// `nitro_worker`, which is exactly how this bit during development) is a
    /// parse error that fails the run loudly, not a run that quietly selects the
    /// wrong tests.
    #[test]
    fn a_worker_response_using_the_old_file_list_coverage_shape_no_longer_parses() {
        let old = r#"{"results":[],"coverage":{"test_a":["foo.py"]}}"#;
        assert!(
            serde_json::from_str::<WorkerResponse>(old).is_err(),
            "a version-skewed worker must fail loudly, not be silently reinterpreted"
        );
    }

    #[test]
    fn coverage_round_trips_with_its_line_numbers() {
        let response = WorkerResponse {
            results: vec![],
            coverage: HashMap::from([(
                "test_a".to_string(),
                HashMap::from([("foo.py".to_string(), vec![2u32, 3])]),
            )]),
            import_coverage: HashMap::from([("foo.py".to_string(), vec![1u32])]),
            error: None,
            missing_test_ids: vec![],
            collected_test_ids: None,
        };
        let back: WorkerResponse =
            serde_json::from_str(&serde_json::to_string(&response).unwrap()).unwrap();
        assert_eq!(back.coverage["test_a"]["foo.py"], vec![2u32, 3]);
        assert_eq!(back.import_coverage["foo.py"], vec![1u32]);
    }

    /// The counterpart to the test above, and the reason `import_coverage` is the
    /// one field on this struct with no default: a response that omits it must
    /// FAIL, not quietly parse as "nothing runs at import". Guessing empty there
    /// would silently reinstate the under-selection it exists to close -- a
    /// function called by a module-level statement would go back to being depended
    /// on by nobody.
    #[test]
    fn a_worker_response_omitting_import_coverage_is_rejected_rather_than_assumed_empty() {
        let without = r#"{"results":[],"coverage":{}}"#;
        assert!(
            serde_json::from_str::<WorkerResponse>(without).is_err(),
            "absence of import coverage must never be read as 'there is none'"
        );
    }

    /// A `RunSummary` from before the result cache existed must still parse, with no
    /// cached tests -- the pre-feature meaning of every summary.
    #[test]
    fn a_run_summary_without_the_cache_fields_parses_with_nothing_cached() {
        let legacy = r#"{"selected":2,"total":9,"passed":2,"failed":0,"failures":[],"fallback_reason":null}"#;
        let summary: RunSummary =
            serde_json::from_str(legacy).expect("a pre-result-cache summary must still parse");
        assert_eq!(summary.cached, 0);
        assert!(summary.cached_test_ids.is_empty());
    }

    /// `ClientResponse::RunResult` is exercised above, but `Error` never was --
    /// every existing call site constructs and matches it as a plain in-memory
    /// Rust value, never through an actual `serde_json::to_string` round trip.
    /// That's the only reason this was never caught: a newtype variant wrapping a
    /// bare `String` cannot be represented under internally-tagged serde
    /// (`#[serde(tag = "kind")]`) at all -- there's nowhere for the tag to go
    /// alongside a JSON string -- so `serde_json::to_string` on any
    /// `ClientResponse::Error` fails outright. Confirmed against the real socket
    /// server via a manual CLI smoke test before fixing this.
    #[test]
    fn client_response_error_round_trips_through_json() {
        let resp = ClientResponse::Error {
            message: "worker run failed: something broke".to_string(),
        };
        let json =
            serde_json::to_string(&resp).expect("ClientResponse::Error must be serializable");
        let back: ClientResponse = serde_json::from_str(&json).unwrap();
        match back {
            ClientResponse::Error { message } => {
                assert_eq!(message, "worker run failed: something broke")
            }
            ClientResponse::RunResult(_) => panic!("expected Error"),
        }
    }
}
