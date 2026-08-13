// Integration tests for `nitro run --no-daemon` -- the CI mode implemented in
// `src/ci.rs`. These exec the real, built `nitro` binary as a subprocess (via
// `CARGO_BIN_EXE_nitro`), never call `ci::run` in-process, and never start a
// `nitrod` daemon -- that combination is the whole point of this mode, and
// the only way to actually prove it works is to run it exactly the way a CI
// job would: one fresh process invocation, no daemon anywhere in sight.

use std::path::Path;
use std::process::{Command, Output};

fn nitro_bin() -> &'static str {
    env!("CARGO_BIN_EXE_nitro")
}

fn git(dir: &Path, args: &[&str]) {
    let status = Command::new("git")
        .args(args)
        .current_dir(dir)
        .status()
        .expect("git should run");
    assert!(status.success(), "git {args:?} failed in {}", dir.display());
}

fn init_repo(dir: &Path) {
    std::fs::create_dir_all(dir).unwrap();
    git(dir, &["init", "-q"]);
    git(dir, &["config", "user.email", "t@t.com"]);
    git(dir, &["config", "user.name", "t"]);
}

fn commit_all(dir: &Path, message: &str) {
    git(dir, &["add", "."]);
    git(dir, &["commit", "-q", "-m", message]);
}

fn head_sha(dir: &Path) -> String {
    let output = Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(dir)
        .output()
        .expect("git rev-parse should run");
    assert!(output.status.success());
    String::from_utf8(output.stdout).unwrap().trim().to_string()
}

/// Two genuinely independent modules, each with its own test file -- so a
/// change to one has no legitimate reason to select the other's test. Mirrors
/// `nitrod`'s own `write_fixture_project_with_two_independent_modules`
/// fixture, which is exactly what this needs to test the same property from
/// the other side of the process boundary.
fn write_two_module_fixture(dir: &Path) {
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(dir.join("foo.py"), "def add(a, b):\n    return a + b\n").unwrap();
    std::fs::write(
        dir.join("test_foo.py"),
        "from foo import add\n\ndef test_add():\n    assert add(1, 2) == 3\n",
    )
    .unwrap();
    std::fs::write(dir.join("bar.py"), "def mul(a, b):\n    return a * b\n").unwrap();
    std::fs::write(
        dir.join("test_bar.py"),
        "from bar import mul\n\ndef test_mul():\n    assert mul(2, 3) == 6\n",
    )
    .unwrap();
}

fn run_no_daemon(dir: &Path, base_ref: &str) -> Output {
    run_no_daemon_with_env(dir, base_ref, &[])
}

fn run_no_daemon_with_env(dir: &Path, base_ref: &str, env: &[(&str, &str)]) -> Output {
    let mut command = Command::new(nitro_bin());
    command
        .args(["run", "--no-daemon", "--base-ref", base_ref, "--verbose"])
        .current_dir(dir);
    for (key, value) in env {
        command.env(key, value);
    }
    command
        .output()
        .expect("nitro run --no-daemon should execute")
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).to_string()
}

/// THE CORE CI SCENARIO: no daemon running anywhere, a fresh process
/// invocation of `nitro run --no-daemon --base-ref <sha>`, against a fixture
/// project -- confirming it selects and runs only the impacted tests, and
/// updates `.nitro/graph.json` on disk for a future job's cache save.
///
/// This simulates two separate CI jobs sharing one cache across runs (the
/// whole reason this mode exists): job 1 is a cold cache with no
/// `.nitro/graph.json` yet, and job 2 restores what job 1 saved.
#[test]
fn no_daemon_mode_selects_and_runs_only_the_impacted_tests_across_two_simulated_ci_jobs() {
    init_and_run_scenario(|dir| {
        write_two_module_fixture(dir);
        init_repo(dir);
        commit_all(dir, "initial commit");
        let initial_sha = head_sha(dir);

        // --- Simulated CI job 1: cold cache, no .nitro/graph.json yet. ---
        // An uncommitted edit to foo.py is what the PR diff looks like against
        // `initial_sha`. Every file is unknown to a brand-new (nonexistent)
        // graph, so this must fall back and run BOTH tests -- establishing real
        // coverage for both, and creating `.nitro/graph.json` for the first time.
        assert!(
            !dir.join(".nitro").join("graph.json").exists(),
            "precondition: no cache restored yet"
        );
        std::fs::write(dir.join("foo.py"), "def add(a, b):\n    return a + b + 0\n").unwrap();

        let job1 = run_no_daemon(dir, &initial_sha);
        assert!(
            job1.status.success(),
            "job 1 should exit 0: {}",
            stdout(&job1)
        );
        let job1_out = stdout(&job1);
        assert!(
            job1_out.contains("2 selected, 2 passed, 0 failed"),
            "job 1 must fall back and run both tests: {job1_out}"
        );
        assert!(
            job1_out.contains("nitro:"),
            "job 1 must report a fallback reason (unknown files on a cold cache): {job1_out}"
        );
        assert!(
            dir.join(".nitro").join("graph.json").exists(),
            "job 1 must have written .nitro/graph.json for the next job's cache save"
        );
        assert!(
            !dir.join(".nitro").join("nitrod.sock").exists(),
            "no daemon may ever be started by --no-daemon -- the socket must not exist"
        );

        // Commit job 1's edit -- CI jobs run against committed diffs, and this
        // establishes the base commit job 2's PR is diffed against.
        commit_all(dir, "job 1's change");
        let job1_sha = head_sha(dir);

        // --- Simulated CI job 2: warm cache, restored from job 1's save. ---
        // Only bar.py changes this time. foo.py is untouched relative to
        // `job1_sha`, so a correct implementation selects ONLY bar's test.
        std::fs::write(dir.join("bar.py"), "def mul(a, b):\n    return a * b + 0\n").unwrap();

        let job2 = run_no_daemon(dir, &job1_sha);
        assert!(
            job2.status.success(),
            "job 2 should exit 0: {}",
            stdout(&job2)
        );
        let job2_out = stdout(&job2);
        assert!(
            job2_out.contains("1 selected, 1 passed, 0 failed"),
            "job 2 must select only bar's test via the warm cache, not fall back: {job2_out}"
        );
        assert!(
            !job2_out.contains("nitro:"),
            "job 2 must NOT report a fallback reason -- foo.py's coverage is known: {job2_out}"
        );
        assert!(
            !dir.join(".nitro").join("nitrod.sock").exists(),
            "no daemon may ever be started by --no-daemon -- the socket must not exist"
        );
    });
}

/// The cold-cache case named explicitly by this task's constraints, isolated
/// from the rest of the scenario above: first-ever CI run for a project, no
/// `.nitro/graph.json` at all, must behave exactly like the daemon path does
/// on a fresh project -- fall back and run everything, rather than silently
/// skipping tests because it has no coverage data yet.
#[test]
fn a_cold_cache_with_no_graph_json_falls_back_to_running_everything_and_creates_one() {
    init_and_run_scenario(|dir| {
        write_two_module_fixture(dir);
        init_repo(dir);
        commit_all(dir, "initial commit");
        let initial_sha = head_sha(dir);

        assert!(
            !dir.join(".nitro").exists(),
            "precondition: no .nitro directory at all yet"
        );
        std::fs::write(dir.join("bar.py"), "def mul(a, b):\n    return a * b + 1\n").unwrap();

        let output = run_no_daemon(dir, &initial_sha);
        let out = stdout(&output);
        // bar.py's edit is deliberately test-breaking, so exit code 1 is
        // expected here -- this test is about selection/fallback, not pass/fail.
        assert!(
            out.contains("2 selected"),
            "a cold cache must fall back to running every known test, not just bar's: {out}"
        );
        assert!(
            out.contains("nitro:"),
            "a cold cache must report why it fell back: {out}"
        );
        assert!(
            out.contains("1 passed"),
            "foo's untouched test must still have run and passed: {out}"
        );
        assert!(
            out.contains("1 failed"),
            "bar's deliberately-broken test must have run and failed: {out}"
        );

        let graph_path = dir.join(".nitro").join("graph.json");
        assert!(
            graph_path.exists(),
            "the fallback run must persist a graph.json for the next job's cache save"
        );
        let graph = nitrod::persist::load(dir);
        assert!(
            graph.known_files().contains("bar.py"),
            "the persisted graph must have real coverage for bar.py: {graph:?}"
        );
    });
}

/// Structural/semantic compatibility between the two paths, per this task's
/// explicit requirement: a `.nitro/graph.json` written by ONE path must be
/// read and interpreted identically by the OTHER. Proven in both directions
/// against the same file across a sequence of runs, alternating which path
/// writes and which reads -- mirroring `nitrod::server`'s own
/// `the_graph_survives_a_simulated_daemon_restart` test, but across the
/// process boundary instead of across an in-memory restart.
#[tokio::test]
async fn the_ci_path_and_the_daemon_path_produce_interchangeable_graphs() {
    let dir = std::env::temp_dir().join(format!("nitro-cli-interop-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    write_two_module_fixture(&dir);
    init_repo(&dir);
    commit_all(&dir, "initial commit");
    let sha0 = head_sha(&dir);
    let project_path_str = dir.to_string_lossy().to_string();

    // --- Write via the CI (one-shot, no-daemon) path. ---
    // Cold cache, edit foo.py only: falls back (fresh graph), runs both,
    // establishes real coverage for both files, saves graph.json.
    std::fs::write(dir.join("foo.py"), "def add(a, b):\n    return a + b + 0\n").unwrap();
    let job1 = run_no_daemon(&dir, &sha0);
    assert!(job1.status.success(), "{}", stdout(&job1));
    assert!(
        stdout(&job1).contains("nitro:"),
        "expected the cold-cache run to fall back: {}",
        stdout(&job1)
    );
    commit_all(&dir, "foo.py edit");
    let sha1 = head_sha(&dir);

    // --- Read via the daemon path (in-process, no socket): edit bar.py only. ---
    // If the graph the CI path wrote is genuinely readable by the daemon
    // path's own `handle_run_with_timeout`, this must take the selective
    // path (foo.py's untouched coverage is known) and select only bar's test.
    std::fs::write(dir.join("bar.py"), "def mul(a, b):\n    return a * b + 0\n").unwrap();
    match nitrod::server::run_once_for_interop_testing(&project_path_str, Some(&sha1)).await {
        nitro_core::protocol::ClientResponse::RunResult(r) => {
            assert_eq!(r.fallback_reason, None, "the daemon path must read the CI path's graph as a known project, not fall back: {r:?}");
            assert_eq!(
                r.selected, 1,
                "only bar.py changed, so only its test may be selected: {r:?}"
            );
            assert_eq!(r.passed, 1);
        }
        nitro_core::protocol::ClientResponse::Error { message } => {
            panic!("expected a RunResult, got error: {message}")
        }
    }
    commit_all(&dir, "bar.py edit");
    let sha2 = head_sha(&dir);

    // --- Write via the daemon path (in-process, no socket): edit foo.py only. ---
    std::fs::write(
        dir.join("foo.py"),
        "def add(a, b):\n    return a + b + 0 + 0\n",
    )
    .unwrap();
    match nitrod::server::run_once_for_interop_testing(&project_path_str, Some(&sha2)).await {
        nitro_core::protocol::ClientResponse::RunResult(r) => {
            assert_eq!(r.fallback_reason, None, "{r:?}");
            assert_eq!(r.selected, 1, "only foo.py changed this time: {r:?}");
            assert_eq!(r.passed, 1);
        }
        nitro_core::protocol::ClientResponse::Error { message } => {
            panic!("expected a RunResult, got error: {message}")
        }
    }
    commit_all(&dir, "foo.py edit 2");
    let sha3 = head_sha(&dir);

    // --- Read via the CI path: edit bar.py only. ---
    // If the graph the daemon path just wrote is genuinely readable by the CI
    // binary, this must also take the selective path and select only bar's
    // test -- completing the round trip in both directions.
    std::fs::write(
        dir.join("bar.py"),
        "def mul(a, b):\n    return a * b + 0 + 0\n",
    )
    .unwrap();
    let job_final = run_no_daemon(&dir, &sha3);
    let out = stdout(&job_final);
    assert!(job_final.status.success(), "{out}");
    assert!(
        !out.contains("nitro:"),
        "the CI path must read the daemon path's graph as a known project, not fall back: {out}"
    );
    assert!(
        out.contains("1 selected, 1 passed, 0 failed"),
        "only bar.py changed: {out}"
    );
}

/// A wide fixture: `files` test files of `per_file` tests each, all importing
/// one `shared.py`, so editing `shared.py` selects every test in the project --
/// a large, multi-file selection, which is the shape `nitrod::pool` splits.
fn write_wide_fixture(dir: &Path, files: usize, per_file: usize) {
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(dir.join("shared.py"), "def step(n):\n    return n + 1\n").unwrap();
    for file in 0..files {
        let mut src = String::from("from shared import step\n\n");
        for test in 0..per_file {
            src.push_str(&format!(
                "def test_m{file}_{test}():\n    assert step(1) == 2\n\n"
            ));
        }
        std::fs::write(dir.join(format!("test_mod{file}.py")), src).unwrap();
    }
}

/// A stand-in for the real `nitro_worker`, used to make worker PROCESSES
/// observable from outside the `nitro` binary.
///
/// `python -m nitro_worker` puts the worker's working directory (the project
/// directory) first on `sys.path`, so a top-level `nitro_worker.py` there is
/// imported instead of the real installed package -- the same shadowing trick
/// `nitrod`'s own server tests use. This one appends its OS process id to the
/// file named by `NITRO_TEST_PID_LOG`, which is the only way to count worker
/// processes from a test that (correctly, per this file's header) only ever
/// execs the real built binary and never calls into `ci::run` in-process.
///
/// The log deliberately lives OUTSIDE the fixture repository. A file inside it
/// would be picked up by `git diff --name-only <base>` once committed, turning
/// the run under test into a fallback over an unknown file instead of the
/// selective run it is supposed to be measuring.
///
/// It must loop rather than answer once: a pooled run hands each newly grown
/// worker a warm-up command (`test_ids: []`, defined by the real worker as
/// "run nothing", answered instantly) before its actual partition, and a
/// worker that fails or exits on that warm-up is dropped from the pool -- so a
/// one-shot fake would silently produce a one-worker run and quietly make this
/// test vacuous. It also must NOT record a pid for the warm-up, so the log
/// counts processes that really ran a batch of tests.
fn write_pid_recording_worker(dir: &Path, files: usize, per_file: usize) {
    let source = format!(
        r#"import json
import os
import sys

TESTS = [
    "test_mod%d.py::test_m%d_%d" % (f, f, t)
    for f in range({files})
    for t in range({per_file})
]


def response_for(ids):
    return {{
        "results": [
            {{"id": i, "passed": True, "duration_ms": 1, "failure_detail": None}}
            for i in ids
        ],
        "coverage": {{
            i: {{"shared.py": [2], i.split("::")[0]: [1]}} for i in ids
        }},
        "import_coverage": {{}},
        "error": None,
        "missing_test_ids": [],
    }}


def main():
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        command = json.loads(line)
        if command.get("cmd") != "run_tests":
            continue
        ids = command.get("test_ids")
        if ids is not None and len(ids) == 0:
            # The pool's warm-up ping: answer immediately, record nothing.
            sys.stdout.write(
                json.dumps(
                    {{
                        "results": [],
                        "coverage": {{}},
                        "import_coverage": {{}},
                        "error": None,
                        "missing_test_ids": [],
                    }}
                )
                + "\n"
            )
            sys.stdout.flush()
            continue
        if ids is None:
            ids = list(TESTS)
        with open(os.environ["NITRO_TEST_PID_LOG"], "a") as log:
            log.write("%d\n" % os.getpid())
        sys.stdout.write(json.dumps(response_for(ids)) + "\n")
        sys.stdout.flush()


main()
"#
    );
    std::fs::write(dir.join("nitro_worker.py"), source).unwrap();
}

/// Where a fixture's worker pid log lives: next to the project directory, not
/// inside it (see `write_pid_recording_worker`).
fn pid_log_path(dir: &Path) -> std::path::PathBuf {
    let mut path = dir.to_path_buf();
    path.set_extension("worker-pids.log");
    path
}

/// Distinct worker process ids recorded since the log was last cleared.
fn recorded_worker_pids(dir: &Path) -> Vec<String> {
    let raw = std::fs::read_to_string(pid_log_path(dir)).unwrap_or_default();
    let mut pids: Vec<String> = raw
        .lines()
        .map(|line| line.trim().to_string())
        .filter(|line| !line.is_empty())
        .collect();
    pids.sort();
    pids.dedup();
    pids
}

/// The CI half of feature #123: `nitro run --no-daemon` must spread a large
/// selection across several worker PROCESSES, not just the daemon path.
///
/// This is the one property that a shared `nitrod::pool` buys and a
/// daemon-only pool would not, so it is asserted the same way the daemon's own
/// pool tests assert it -- on real process count, not on timing. A CI job gets
/// no warm-daemon advantage at all, so its wall clock is almost entirely test
/// execution: exactly the part a pool shortens.
///
/// `NITRO_MAX_WORKERS=4` is set on the child so the result does not depend on
/// how many cores the machine running this test happens to have (the variable
/// is clamped to the 1..=8 range, not to the core count). The assertion is
/// "more than one process", not "exactly four": growing the pool is
/// best-effort by design, and one worker that fails to spawn must degrade the
/// run to slower-but-correct rather than fail it.
#[test]
fn no_daemon_mode_runs_a_large_selection_across_several_worker_processes() {
    init_and_run_scenario(|dir| {
        let files = 6;
        let per_file = 3; // 18 tests over 6 files -- above the pool's floor of 12
        write_wide_fixture(dir, files, per_file);
        write_pid_recording_worker(dir, files, per_file);
        init_repo(dir);
        commit_all(dir, "initial commit");
        let sha0 = head_sha(dir);

        let log_path = pid_log_path(dir);
        let _ = std::fs::remove_file(&log_path);
        let log = log_path.to_string_lossy().to_string();
        let env = [("NITRO_MAX_WORKERS", "4"), ("NITRO_TEST_PID_LOG", &log[..])];

        // Cold cache: falls back, runs everything on the primary worker alone
        // (a fallback run has no explicit test IDs to partition), and seeds the
        // graph with coverage for all 18 tests.
        std::fs::write(
            dir.join("shared.py"),
            "def step(n):\n    return n + 1 + 0\n",
        )
        .unwrap();
        let seed = run_no_daemon_with_env(dir, &sha0, &env);
        let seed_out = stdout(&seed);
        assert!(
            seed.status.success(),
            "seeding run should exit 0: {seed_out}"
        );
        assert!(
            seed_out.contains(&format!("{} selected", files * per_file)),
            "the cold-cache run must fall back and run every test: {seed_out}"
        );
        assert_eq!(
            recorded_worker_pids(dir).len(),
            1,
            "a fallback run has no explicit IDs to partition, so it must stay on one worker"
        );
        commit_all(dir, "shared.py edit");
        let sha1 = head_sha(dir);

        // Clear the log so the next run's processes are counted on their own.
        std::fs::remove_file(&log_path).unwrap();

        // Warm cache: editing shared.py selects all 18 tests across 6 files,
        // which is what the pool exists for.
        std::fs::write(
            dir.join("shared.py"),
            "def step(n):\n    return n + 1 + 0 + 0\n",
        )
        .unwrap();
        let pooled = run_no_daemon_with_env(dir, &sha1, &env);
        let pooled_out = stdout(&pooled);
        assert!(
            pooled.status.success(),
            "pooled run should exit 0: {pooled_out}"
        );
        assert!(
            !pooled_out.contains("nitro:"),
            "shared.py is a known file, so this must be a selective run, not a fallback: {pooled_out}"
        );
        assert!(
            pooled_out.contains(&format!(
                "{} selected, {} passed, 0 failed",
                files * per_file,
                files * per_file
            )),
            "every test covers shared.py, so all of them must be selected -- and every one of them must \
             come back exactly once from the merged pooled response: {pooled_out}"
        );

        let pids = recorded_worker_pids(dir);
        assert!(
            pids.len() > 1,
            "a large CI selection must run across several worker processes, not one: recorded pids {pids:?} \
             from output: {pooled_out}"
        );
        assert!(
            !dir.join(".nitro").join("nitrod.sock").exists(),
            "no daemon may ever be started by --no-daemon, pooled or not"
        );
    });
}

/// The other half of the same guarantee, on the CI path: a small selection
/// must not pay for extra interpreters. `nitro run --no-daemon` is a one-shot,
/// so every worker it spawns is spawned from cold -- making a needless pool
/// even more expensive here than in the daemon, where the extra processes at
/// least survive to the next request.
#[test]
fn no_daemon_mode_keeps_a_small_selection_on_a_single_worker_process() {
    init_and_run_scenario(|dir| {
        let files = 2;
        let per_file = 2; // 4 tests -- well below the pool's floor of 12
        write_wide_fixture(dir, files, per_file);
        write_pid_recording_worker(dir, files, per_file);
        init_repo(dir);
        commit_all(dir, "initial commit");
        let sha0 = head_sha(dir);

        let log_path = pid_log_path(dir);
        let _ = std::fs::remove_file(&log_path);
        let log = log_path.to_string_lossy().to_string();
        let env = [("NITRO_MAX_WORKERS", "4"), ("NITRO_TEST_PID_LOG", &log[..])];

        std::fs::write(
            dir.join("shared.py"),
            "def step(n):\n    return n + 1 + 0\n",
        )
        .unwrap();
        let seed = run_no_daemon_with_env(dir, &sha0, &env);
        assert!(
            seed.status.success(),
            "seeding run should exit 0: {}",
            stdout(&seed)
        );
        commit_all(dir, "shared.py edit");
        let sha1 = head_sha(dir);

        std::fs::remove_file(&log_path).unwrap();
        std::fs::write(
            dir.join("shared.py"),
            "def step(n):\n    return n + 1 + 0 + 0\n",
        )
        .unwrap();
        let output = run_no_daemon_with_env(dir, &sha1, &env);
        let out = stdout(&output);
        assert!(output.status.success(), "{out}");
        assert!(
            out.contains("4 selected, 4 passed, 0 failed"),
            "expected a small selective run: {out}"
        );
        assert_eq!(
            recorded_worker_pids(dir).len(),
            1,
            "a 4-test selection must stay on the single worker the CI path already spawns: {out}"
        );
    });
}

// --- the result cache, on the daemon-free path ---

/// A plain `nitro run --no-daemon`, with no `--base-ref`.
///
/// The result cache is only ever consulted on this shape: `--base-ref` asks git's
/// question and scans no content hashes, so there is nothing to fingerprint
/// against and every selected test runs for real (see `ci.rs`'s module doc). Every
/// other test in this file uses `--base-ref`, which is why this variant exists
/// only here.
///
/// `PYTHONPATH` points the spawned binary's worker subprocess at THIS checkout's
/// `nitro_worker`. `python3 -m nitro_worker` otherwise resolves through the
/// ambient environment, which on a development machine is an editable install
/// pinned to ONE working copy of this repository -- inside a git worktree, that is
/// somebody else's tree, and a worker without the `executed` field reports every
/// result as not-known-to-have-executed, so nothing is ever cached and this test
/// would fail while the feature works. (`nitrod`'s own `WarmWorker::spawn` does
/// the same thing under `#[cfg(test)]`; that does not reach here, because this
/// test execs the real built binary, in which `cfg(test)` is false.) Set only on
/// this test's invocations: the tests above deliberately leave the ambient worker
/// alone so both sides of the daemon/CI interchangeability comparison use the
/// same one.
fn run_no_daemon_plain(dir: &Path) -> Output {
    Command::new(nitro_bin())
        .args(["run", "--no-daemon", "--verbose"])
        .current_dir(dir)
        .env(
            "PYTHONPATH",
            concat!(env!("CARGO_MANIFEST_DIR"), "/../../python"),
        )
        .output()
        .expect("nitro run --no-daemon should execute")
}

/// THE CACHE, on the CI path, proven the same way the daemon's own cache tests
/// prove it: with a side effect, not with a count in the summary.
///
/// A CI job re-running tests on a tree it has already seen pass -- a flaky-retry
/// re-run, a re-queued job, an agent bouncing between two states -- is exactly the
/// case the cache exists to make free, and this path has no warm daemon to fall
/// back on, so it is where not running a test is worth the most. The counter file
/// is what separates "reported as passing" from "executed again": the summary says
/// `1 passed` either way.
///
/// The counter lives OUTSIDE the project directory, for the same reason the
/// daemon's cache tests put it there: inside, it would be an untracked file the
/// graph has no coverage for, so every run would see an unknown changed file, trip
/// the safety fallback, and never reach the cache at all.
#[test]
fn no_daemon_mode_reports_a_known_pass_from_cache_without_re_executing_the_test() {
    init_and_run_scenario(|dir| {
        let counter = dir.with_extension("counter");
        let _ = std::fs::remove_file(&counter);

        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join("foo.py"), "def add(a, b):\n    return a + b\n").unwrap();
        std::fs::write(
            dir.join("test_foo.py"),
            format!(
                "from foo import add\n\n\ndef test_add():\n    \
                 with open({counter:?}, \"a\") as handle:\n        handle.write(\"x\")\n    \
                 assert add(1, 2) == 3\n",
                counter = counter.to_string_lossy()
            ),
        )
        .unwrap();
        init_repo(dir);
        commit_all(dir, "init");

        let executions = || {
            std::fs::read_to_string(&counter)
                .map(|c| c.len())
                .unwrap_or(0)
        };

        // Job 1: cold cache, no `.nitro/graph.json`, so every file is unknown, the
        // safety fallback fires, and the test really runs -- which is what records
        // the pass for this content.
        let first = run_no_daemon_plain(dir);
        assert!(first.status.success(), "job 1 failed: {}", stdout(&first));
        assert!(
            stdout(&first).contains("1 selected, 1 passed"),
            "the cold-cache run must really run the test: {}",
            stdout(&first)
        );
        assert_eq!(executions(), 1, "job 1 must really have executed the test");

        // Job 2: an edit. The test is selected and runs for real -- this content has
        // never passed before.
        std::fs::write(dir.join("foo.py"), "def add(a, b):\n    return a + b + 0\n").unwrap();
        let second = run_no_daemon_plain(dir);
        assert!(second.status.success(), "job 2 failed: {}", stdout(&second));
        assert!(
            !stdout(&second).contains("from cache"),
            "content that has never passed must not be served from cache: {}",
            stdout(&second)
        );
        assert_eq!(executions(), 2, "job 2 must really have executed the test");

        // Job 3: back to job 1's exact content. It differs from the hashes recorded
        // at the end of job 2, so the test IS still selected -- but every file it
        // depends on is byte-identical to a state it has already passed in.
        std::fs::write(dir.join("foo.py"), "def add(a, b):\n    return a + b\n").unwrap();
        let third = run_no_daemon_plain(dir);
        let out = stdout(&third);
        assert!(third.status.success(), "job 3 failed: {out}");
        assert!(
            out.contains("1 selected, 1 passed, 0 failed"),
            "a cache-skipped test must still be reported as selected and passing: {out}"
        );
        assert!(
            out.contains("1 of those not re-executed"),
            "the CI path must say so when it reports a result it did not just produce: {out}"
        );
        assert!(
            out.contains("CACHED test_foo.py::test_add"),
            "--verbose must name the test that was not run: {out}"
        );
        assert_eq!(
            executions(),
            2,
            "THE FEATURE, on the daemon-free path: the test must NOT have been executed a third \
             time -- its dependencies are byte-identical to a state it already passed in"
        );
    });
}

/// Runs `scenario` against a freshly created, unique temp directory, cleaning
/// up beforehand the same way the rest of this workspace's fixture helpers do
/// (a stale directory from a previous failed run must not leak into this one).
fn init_and_run_scenario(scenario: impl FnOnce(&Path)) {
    let dir = std::env::temp_dir().join(format!(
        "nitro-cli-ci-mode-test-{}-{}",
        std::process::id(),
        unique_suffix()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    scenario(&dir);
}

/// Distinguishes the two `#[test]` functions above (which otherwise share a
/// process id and would collide on the same temp directory if run in the
/// same test binary invocation, which `cargo test` does by default).
fn unique_suffix() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    COUNTER.fetch_add(1, Ordering::SeqCst)
}

/// `nitro impact`: the prediction must match what a real run would do, must
/// write NOTHING (a query asked twice gives the same answer twice), and must
/// go quiet once the predicted run has actually happened.
///
/// Same no-daemon shape as the rest of this file -- impact never talks to a
/// socket at all, so this is its natural habitat. The baseline is established
/// with a real plain run (working-tree mode, so content hashes get recorded);
/// the edit then makes `impact` predict exactly the one test the edit touches,
/// twice; the real run consumes the change; `impact` then predicts nothing.
#[test]
fn impact_predicts_the_blast_radius_without_running_or_writing_anything() {
    let dir = std::env::temp_dir().join(format!("nitro-impact-query-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    write_two_module_fixture(&dir);
    init_repo(&dir);
    commit_all(&dir, "init");

    // Baseline: a real run, so the graph records coverage and content hashes.
    let baseline = run_no_daemon_plain(&dir);
    assert!(baseline.status.success(), "{}", stdout(&baseline));

    // The edit whose blast radius we ask about.
    std::fs::write(dir.join("foo.py"), "def add(a, b):\n    return a + b + 0\n").unwrap();

    let graph_before = std::fs::read(dir.join(".nitro/graph.json")).unwrap();
    let ask = |args: &[&str]| {
        let output = Command::new(nitro_bin())
            .args(args)
            .current_dir(&dir)
            .env(
                "PYTHONPATH",
                concat!(env!("CARGO_MANIFEST_DIR"), "/../../python"),
            )
            .output()
            .expect("nitro impact should execute");
        assert!(
            output.status.success(),
            "impact must exit 0: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        stdout(&output)
    };

    let first = ask(&["impact", "--json"]);
    let parsed: serde_json::Value = serde_json::from_str(first.trim()).unwrap();
    let report = &parsed["impact"];
    assert_eq!(
        report["changed_files"],
        serde_json::json!(["foo.py"]),
        "{report}"
    );
    assert_eq!(
        report["would_run"],
        serde_json::json!(["test_foo.py::test_add"]),
        "exactly the touched module's test, nothing else: {report}"
    );
    assert_eq!(report["fallback_reason"], serde_json::Value::Null);

    // Repeatable: same question, same answer, and the graph file is untouched.
    let second = ask(&["impact", "--json"]);
    assert_eq!(first, second, "a query must not consume its own answer");
    assert_eq!(
        graph_before,
        std::fs::read(dir.join(".nitro/graph.json")).unwrap(),
        "impact must never write the graph"
    );

    // The human form carries the same answer.
    let human = ask(&["impact"]);
    assert!(human.contains("WOULD RUN test_foo.py::test_add"), "{human}");

    // After the real run consumes the change, the same query predicts nothing.
    let run = run_no_daemon_plain(&dir);
    assert!(run.status.success(), "{}", stdout(&run));
    let after = ask(&["impact", "--json"]);
    let parsed: serde_json::Value = serde_json::from_str(after.trim()).unwrap();
    assert_eq!(
        parsed["impact"]["would_run"],
        serde_json::json!([]),
        "{after}"
    );
    assert_eq!(parsed["impact"]["changed_files"], serde_json::json!([]));
}
