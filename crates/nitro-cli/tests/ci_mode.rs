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
    Command::new(nitro_bin())
        .args(["run", "--no-daemon", "--base-ref", base_ref, "--verbose"])
        .current_dir(dir)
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
