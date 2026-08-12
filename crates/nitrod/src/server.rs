use crate::worker::WarmWorker;
use anyhow::Result;
use nitro_core::diff::changed_files;
use nitro_core::graph::DependencyGraph;
use nitro_core::protocol::{ClientRequest, ClientResponse, RunSummary};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::Mutex;

/// One warm worker + one dependency graph per project the daemon has been asked
/// about -- a single daemon process can serve multiple projects over its lifetime.
type ProjectState = Arc<Mutex<HashMap<PathBuf, (WarmWorker, DependencyGraph)>>>;

/// Ceiling on a single worker round trip. The worker's own `read_line` has no
/// timeout of its own (see Task 6), so a wedged Python subprocess would
/// otherwise hang a client's `Run` request forever with no way to know
/// anything went wrong. This bounds that at the server boundary instead.
const WORKER_RUN_TIMEOUT: Duration = Duration::from_secs(120);

pub async fn serve(socket_path: &Path) -> Result<()> {
    let _ = std::fs::remove_file(socket_path);
    if let Some(parent) = socket_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let listener = UnixListener::bind(socket_path)?;
    let state: ProjectState = Arc::new(Mutex::new(HashMap::new()));

    loop {
        let (stream, _) = listener.accept().await?;
        let state = state.clone();
        tokio::spawn(async move {
            if let Err(e) = handle_client(stream, state).await {
                eprintln!("nitrod: client handler error: {e}");
            }
        });
    }
}

async fn handle_client(stream: UnixStream, state: ProjectState) -> Result<()> {
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);
    let mut line = String::new();
    reader.read_line(&mut line).await?;

    let request: ClientRequest = serde_json::from_str(line.trim())?;
    let response = match request {
        ClientRequest::Run { project_path, base_ref, .. } => handle_run(&project_path, base_ref.as_deref(), state).await,
    };

    let mut out = serde_json::to_string(&response)?;
    out.push('\n');
    write_half.write_all(out.as_bytes()).await?;
    Ok(())
}

/// Production entry point -- always uses the real `WORKER_RUN_TIMEOUT`.
/// Delegates to `handle_run_with_timeout`, which takes the timeout as a
/// parameter so tests can override it with something far shorter than 120s
/// to exercise the timeout-eviction path without actually waiting 120s.
async fn handle_run(project_path: &str, base_ref: Option<&str>, state: ProjectState) -> ClientResponse {
    handle_run_with_timeout(project_path, base_ref, state, WORKER_RUN_TIMEOUT).await
}

async fn handle_run_with_timeout(project_path: &str, base_ref: Option<&str>, state: ProjectState, worker_timeout: Duration) -> ClientResponse {
    let path = PathBuf::from(project_path);

    let files = match changed_files(&path, base_ref) {
        Ok(f) => f,
        Err(e) => return ClientResponse::Error { message: format!("failed to compute changed files: {e}") },
    };

    let mut state = state.lock().await;
    if !state.contains_key(&path) {
        let worker = match WarmWorker::spawn(&path).await {
            Ok(w) => w,
            Err(e) => return ClientResponse::Error { message: format!("failed to start worker: {e}") },
        };
        state.insert(path.clone(), (worker, crate::persist::load(&path)));
    }
    let (worker, graph) = state.get_mut(&path).unwrap();

    // NOTE: the brief's reference implementation here also forced test_ids to
    // None (i.e. "run everything") whenever `files.is_empty() &&
    // graph.known_files().is_empty()`, framed as covering "the very first run
    // ever, when the graph has no data at all". That's wrong on its own
    // terms: `graph.impacted_tests(&[])` already returns an empty selection
    // with `fallback_reason: None` for zero changed files regardless of graph
    // state (see nitro-core's own
    // `no_changed_files_at_all_selects_nothing_and_does_not_fall_back` test),
    // and the safety invariant's fallback path is already fully handled by
    // `selection.fallback_reason.is_some()` below (an empty graph plus a real
    // changed file trips the graph's own unknown-file fallback). The extra
    // clause made a fresh project's first *no-op* request (zero git diff)
    // run the whole suite anyway, which is exactly what this task's own test
    // (`a_client_run_request_gets_a_run_result_back`) asserts must NOT
    // happen: `selected` must be 0 with no fallback when nothing changed.
    // Dropped for that reason.
    let selection = graph.impacted_tests(&files);
    let test_ids = if selection.fallback_reason.is_some() {
        None // run everything: the safety invariant fired inside the graph
    } else if selection.test_ids.is_empty() {
        return ClientResponse::RunResult(RunSummary {
            selected: 0,
            total: graph.known_files().len(),
            passed: 0,
            failed: 0,
            failures: vec![],
            fallback_reason: None,
        });
    } else {
        Some(selection.test_ids.clone())
    };

    // Bind the timeout's result before matching on it (rather than matching on
    // the awaited expression directly) so the `worker`/`graph` borrows end
    // here, before the error arms below need to mutate `state` again.
    let timeout_result = tokio::time::timeout(worker_timeout, worker.run_tests(test_ids)).await;

    let worker_response = match timeout_result {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => {
            // The worker call completed (no timeout) but returned an error --
            // e.g. the process died and `run_tests`'s `read_line` hit EOF.
            // That process is gone or in an unknown state either way, so
            // leaving it in `state` would make every subsequent request for
            // this project fail the same way forever, with no way to recover
            // short of restarting the whole daemon. Evict it so the next
            // request spawns a fresh worker instead -- same reasoning as the
            // timeout arm below: losing this project's accumulated graph
            // coverage here is safe, since the safety invariant just makes
            // the next request over-select rather than under-select.
            state.remove(&path);
            return ClientResponse::Error { message: format!("worker run failed: {e}") };
        }
        Err(_) => {
            // The call was cancelled mid-flight, but the underlying process is
            // still running and may write its response later. Leaving this
            // WarmWorker in `state` would let the next request for this
            // project send a new command and then read that stale response
            // instead -- silently reporting results for a run that never
            // happened. Evict it so the next request spawns a fresh worker;
            // losing this project's accumulated graph coverage is safe, since
            // the safety invariant just makes the next request over-select
            // rather than under-select.
            //
            // This does NOT kill the wedged `python -m nitro_worker` process
            // itself -- WarmWorker's `child` field is private with no
            // `kill_on_drop`, so the process leaks until the OS reaps it or
            // the daemon exits. Killing it needs a change to worker.rs, which
            // is out of this file's scope; flagged as a follow-up concern.
            state.remove(&path);
            return ClientResponse::Error {
                message: format!(
                    "worker run timed out after {}s -- the nitro_worker process may be wedged",
                    worker_timeout.as_secs()
                ),
            };
        }
    };

    // The worker empirically confirmed -- each ID independently, via its own
    // solo `pytest --collect-only <that id>` pass; see nitro_worker's
    // `_run_tests` and `_check_single_id` -- that these specific requested IDs
    // no longer exist in the codebase: a test deleted or renamed since the
    // graph last recorded coverage for it. An ID reaches this list only on
    // positive evidence that pytest really did look for it and not find it;
    // anything that merely fails to prove an ID is gone (a broken
    // `conftest.py`, a `SyntaxError`, a collection that never started) is
    // reported as an error instead and never pruned, because a wrong prune
    // here silently stops a real test from ever being selected again.
    // Prune the confirmed ones from the persisted graph and
    // re-save immediately, matching Task 9's existing save-after-run wiring
    // below, so this heals durably across daemon restarts, not just once in
    // memory. This runs regardless of whether `worker_response.error` ends up
    // set below (the worker may have successfully retried with only the
    // still-valid IDs, in which case `error` is `None` and this is the whole
    // fix -- or the retry itself may have hit a separate real problem, in
    // which case `error` is still `Some` and a hard error still surfaces, but
    // the confirmed-stale IDs are just as genuinely gone either way, so
    // there's no reason to withhold pruning them).
    if !worker_response.missing_test_ids.is_empty() {
        for stale_id in &worker_response.missing_test_ids {
            graph.prune_test(stale_id);
        }
        let _ = crate::persist::save(&path, graph);
    }

    if let Some(err) = worker_response.error {
        // The worker process itself is healthy and answered normally -- this is
        // pytest reporting it could not complete a collect-and-run pass at all
        // (see nitro_worker's `_run_tests`), not a transport failure. Don't evict:
        // the same warm process can serve the next request just fine once
        // whatever's broken in the project (e.g. a SyntaxError) is fixed. Report
        // it as an error rather than falling through to a RunResult -- otherwise
        // `worker_response.results` being empty would be indistinguishable from
        // "nothing needed to run," silently hiding a broken run behind "0
        // selected, 0 passed, 0 failed".
        return ClientResponse::Error { message: format!("worker run failed: {err}") };
    }

    for result in &worker_response.results {
        if let Some(files) = worker_response.coverage.get(&result.id) {
            graph.record_coverage(&result.id, files);
        }
    }
    let _ = crate::persist::save(&path, graph);

    let passed = worker_response.results.iter().filter(|r| r.passed).count();
    let failed = worker_response.results.len() - passed;
    let failures = worker_response.results.iter().filter(|r| !r.passed).cloned().collect();

    ClientResponse::RunResult(RunSummary {
        selected: worker_response.results.len(),
        total: worker_response.results.len().max(graph.known_files().len()),
        passed,
        failed,
        failures,
        fallback_reason: selection.fallback_reason,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use nitro_core::protocol::{ClientRequest, ClientResponse};
    use std::fs;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::UnixStream;

    #[tokio::test]
    async fn a_client_run_request_gets_a_run_result_back() {
        let dir = std::env::temp_dir().join(format!("nitrod-server-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("foo.py"), "def add(a, b):\n    return a + b\n").unwrap();
        fs::write(dir.join("test_foo.py"), "from foo import add\n\ndef test_add():\n    assert add(1, 2) == 3\n").unwrap();
        // No git repo here on purpose: no base ref means the diff module diffs
        // against the working tree, which is empty of commits -- exercised for real
        // git behavior in Task 4's own tests; here we only need the server plumbing,
        // so a git repo with one commit and no further changes exercises the
        // "no changed files -> nothing selected" path cleanly.
        std::process::Command::new("git").args(["init", "-q"]).current_dir(&dir).status().unwrap();
        std::process::Command::new("git").args(["config", "user.email", "t@t.com"]).current_dir(&dir).status().unwrap();
        std::process::Command::new("git").args(["config", "user.name", "t"]).current_dir(&dir).status().unwrap();
        std::process::Command::new("git").args(["add", "."]).current_dir(&dir).status().unwrap();
        std::process::Command::new("git").args(["commit", "-q", "-m", "init"]).current_dir(&dir).status().unwrap();

        let socket_path = dir.join("nitrod.sock");
        let socket_path_clone = socket_path.clone();
        tokio::spawn(async move {
            serve(&socket_path_clone).await.unwrap();
        });
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;

        let mut stream = UnixStream::connect(&socket_path).await.expect("should connect to daemon socket");
        let request = ClientRequest::Run { project_path: dir.to_string_lossy().to_string(), base_ref: None, verbose: false };
        let mut line = serde_json::to_string(&request).unwrap();
        line.push('\n');
        stream.write_all(line.as_bytes()).await.unwrap();

        let mut buf = vec![0u8; 8192];
        let n = stream.read(&mut buf).await.unwrap();
        let response: ClientResponse = serde_json::from_slice(&buf[..n]).unwrap();

        match response {
            ClientResponse::RunResult(summary) => {
                // No changed files relative to the working tree (nothing modified
                // since the commit) -- nothing selected, no fallback triggered.
                assert_eq!(summary.selected, 0);
                assert_eq!(summary.fallback_reason, None);
            }
            ClientResponse::Error { message: e } => panic!("expected RunResult, got error: {e}"),
        }
    }

    /// A real end-to-end socket round trip that actually produces
    /// `ClientResponse::Error`, not just `RunResult` -- `a_client_run_request_gets_a_run_result_back`
    /// above never exercises this path. This is deliberately the one gap that let the
    /// original bug through: `handle_run_with_timeout`'s own unit tests construct and
    /// match `ClientResponse::Error` as a plain in-memory Rust value, and
    /// `handle_client`'s `serde_json::to_string(&response)` -- the exact call that
    /// failed at runtime for the old `Error(String)` tuple-variant shape -- was never
    /// actually invoked with an `Error` value by any prior test. Sending a request for
    /// a `project_path` that isn't a git repository at all trips
    /// `"failed to compute changed files: {e}"` in `handle_run` before anything else
    /// runs, which is the cheapest reliable way to force a real `ClientResponse::Error`
    /// out of the live server over the wire.
    #[tokio::test]
    async fn a_client_error_request_gets_a_real_error_response_back_over_the_socket() {
        let dir = std::env::temp_dir().join(format!("nitrod-server-error-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        // No `git init` here on purpose -- `changed_files` shells out to `git diff`,
        // which fails immediately against a directory that isn't a git repository at
        // all, tripping `handle_run`'s "failed to compute changed files" error arm.

        let socket_path = dir.join("nitrod.sock");
        let socket_path_clone = socket_path.clone();
        tokio::spawn(async move {
            serve(&socket_path_clone).await.unwrap();
        });
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;

        let mut stream = UnixStream::connect(&socket_path).await.expect("should connect to daemon socket");
        let request = ClientRequest::Run { project_path: dir.to_string_lossy().to_string(), base_ref: None, verbose: false };
        let mut line = serde_json::to_string(&request).unwrap();
        line.push('\n');
        stream.write_all(line.as_bytes()).await.unwrap();

        let mut buf = vec![0u8; 8192];
        // If `serde_json::to_string(&response)` fails server-side (the original bug:
        // `ClientResponse::Error(String)` couldn't be serialized under internal
        // tagging at all), `handle_client` propagates that as an `Err`, the spawned
        // task returns without ever calling `write_all`, and the connection just
        // closes with zero bytes written -- `stream.read` would return `Ok(0)`
        // (EOF) here rather than any error, so asserting a real parse below is what
        // actually catches that failure mode, not merely that `read` succeeded.
        let n = stream.read(&mut buf).await.unwrap();
        assert!(n > 0, "connection closed with no bytes written -- the server likely failed to serialize its response");

        let response: ClientResponse =
            serde_json::from_slice(&buf[..n]).expect("the bytes read off the socket must parse as a valid ClientResponse");

        match response {
            ClientResponse::Error { message } => {
                assert!(
                    message.contains("failed to compute changed files"),
                    "expected the git-diff failure message, got: {message}"
                );
            }
            ClientResponse::RunResult(r) => {
                panic!("expected an Error response for a non-git-repo project_path, got a RunResult: {r:?}")
            }
        }
    }

    /// Task 5 flagged this as a known gap ("no error channel in the protocol"),
    /// and it's not hypothetical: an agent's edit landing a genuine SyntaxError is
    /// an entirely ordinary thing to happen mid-session with the tool this whole
    /// project exists to serve. Without this, `handle_run_with_timeout` reports a
    /// pytest collection failure as a clean "0 selected, 0 passed, 0 failed"
    /// `RunResult` -- silently indistinguishable from "nothing needed to run".
    #[tokio::test]
    async fn a_pytest_collection_failure_is_surfaced_as_an_error_not_a_silent_success() {
        let dir = std::env::temp_dir().join(format!("nitrod-server-collect-fail-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        write_fixture_project_with_a_pending_change(&dir);

        let project_path = dir.to_string_lossy().to_string();
        let state: ProjectState = Arc::new(Mutex::new(HashMap::new()));

        // First call: foo.py is unknown to a fresh graph, so the safety invariant
        // falls back to running everything -- which also establishes real
        // coverage for foo.py/test_foo.py against the real nitro_worker, needed
        // so the second call below takes the *selective* path instead of another
        // fallback.
        let first = handle_run_with_timeout(&project_path, None, state.clone(), std::time::Duration::from_secs(30)).await;
        match &first {
            ClientResponse::RunResult(r) => assert!(r.fallback_reason.is_some(), "expected the first run to fall back: {r:?}"),
            ClientResponse::Error { message: e } => panic!("expected a RunResult for the first (fallback) run, got error: {e}"),
        }

        // Introduce a genuine SyntaxError in foo.py -- `//` is not a Python
        // comment (it's the floor-division operator). The next diff still shows
        // foo.py as changed, and the graph now has coverage for it from the first
        // call, so this triggers the *selective* path (worker.run_tests(Some(ids))),
        // not another fallback -- but pytest can't even collect the module that
        // imports it.
        fs::write(dir.join("foo.py"), "def add(a, b):\n    return a + b\n// not a comment\n").unwrap();

        let second = handle_run_with_timeout(&project_path, None, state.clone(), std::time::Duration::from_secs(30)).await;
        match second {
            ClientResponse::Error { message: e } => {
                assert!(e.contains("worker run failed"), "expected the collection failure to be surfaced as an error, got: {e}")
            }
            ClientResponse::RunResult(r) => panic!(
                "a pytest collection failure must be surfaced as an error, not silently reported as a clean RunResult: {r:?}"
            ),
        }

        // The worker process itself answered normally (this is not a transport
        // failure like the timeout/dead-worker cases above) -- it must stay in
        // state so the next request, once the SyntaxError is fixed, can reuse it.
        let locked = state.lock().await;
        assert!(
            locked.contains_key(&PathBuf::from(&project_path)),
            "a collection-failure response is not a transport failure -- the healthy worker must stay in state"
        );
    }

    /// Proves the graph genuinely survives a daemon restart, not just that
    /// `persist::save`/`persist::load` work in isolation (that's covered by
    /// `persist.rs`'s own tests). A daemon restart is, from `handle_run_with_timeout`'s
    /// point of view, exactly "a brand-new, empty `ProjectState`" -- the in-memory
    /// map is gone, but `.nitro/graph.json` on disk is not. So this constructs two
    /// *separate* `ProjectState`s against the *same* fixture directory: the second
    /// one stands in for the daemon process having been killed and relaunched.
    #[tokio::test]
    async fn the_graph_survives_a_simulated_daemon_restart() {
        let dir = std::env::temp_dir().join(format!("nitrod-server-restart-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        write_fixture_project_with_a_pending_change(&dir);
        let project_path = dir.to_string_lossy().to_string();

        // "Daemon instance #1": foo.py is unknown to a fresh graph, so the safety
        // invariant falls back to running everything -- which also establishes real
        // coverage for foo.py/test_foo.py and, per this task's wiring, persists it to
        // `.nitro/graph.json` after the run.
        let first_daemon_state: ProjectState = Arc::new(Mutex::new(HashMap::new()));
        let first =
            handle_run_with_timeout(&project_path, None, first_daemon_state.clone(), std::time::Duration::from_secs(30)).await;
        match &first {
            ClientResponse::RunResult(r) => assert!(r.fallback_reason.is_some(), "expected the first run to fall back: {r:?}"),
            ClientResponse::Error { message: e } => panic!("expected a RunResult for the first (fallback) run, got error: {e}"),
        }

        // "Daemon instance #2": a brand-new, empty `ProjectState` -- nothing carried
        // over in memory, simulating the daemon process having been killed and
        // relaunched. The uncommitted change to foo.py from the fixture setup is
        // still there (never committed, never reverted), so `changed_files` reports
        // the same diff again. If the graph did NOT survive the restart, foo.py
        // would be unknown to this fresh state's graph and this would fall back
        // again, exactly like the first call did.
        let second_daemon_state: ProjectState = Arc::new(Mutex::new(HashMap::new()));
        let second =
            handle_run_with_timeout(&project_path, None, second_daemon_state.clone(), std::time::Duration::from_secs(30)).await;
        match second {
            ClientResponse::RunResult(r) => {
                assert_eq!(
                    r.fallback_reason, None,
                    "the graph should have been reloaded from disk after the simulated restart, so foo.py is a known file and this must take the selective path, not fall back again: {r:?}"
                );
                assert!(r.selected >= 1, "expected at least the test covering foo.py to be selected: {r:?}");
            }
            ClientResponse::Error { message: e } => panic!("expected a RunResult for the post-restart run, got error: {e}"),
        }
    }

    /// Sets up a git repo with one committed file plus one *uncommitted*
    /// modification, so `changed_files` reports a real diff. On a fresh
    /// `ProjectState`, that unknown-to-the-graph changed file trips the
    /// safety-invariant fallback (`test_ids: None`), which is what actually
    /// gets `handle_run_with_timeout` to call `worker.run_tests` at all --
    /// without a real diff, the empty-selection early return in
    /// `handle_run_with_timeout` would return before ever touching the
    /// worker, and these tests wouldn't exercise anything.
    fn write_fixture_project_with_a_pending_change(dir: &std::path::Path) {
        fs::create_dir_all(dir).unwrap();
        fs::write(dir.join("foo.py"), "def add(a, b):\n    return a + b\n").unwrap();
        fs::write(dir.join("test_foo.py"), "from foo import add\n\ndef test_add():\n    assert add(1, 2) == 3\n").unwrap();
        std::process::Command::new("git").args(["init", "-q"]).current_dir(dir).status().unwrap();
        std::process::Command::new("git").args(["config", "user.email", "t@t.com"]).current_dir(dir).status().unwrap();
        std::process::Command::new("git").args(["config", "user.name", "t"]).current_dir(dir).status().unwrap();
        std::process::Command::new("git").args(["add", "."]).current_dir(dir).status().unwrap();
        std::process::Command::new("git").args(["commit", "-q", "-m", "init"]).current_dir(dir).status().unwrap();
        fs::write(dir.join("foo.py"), "def add(a, b):\n    return a + b + 0\n").unwrap();
    }

    /// Shadows the real, installed `nitro_worker` package with a fake,
    /// single-file one for the duration of the test. `python -m <name>` puts
    /// the current working directory first on `sys.path`, so a top-level
    /// `nitro_worker.py` inside the fixture project is found before the real
    /// installed package -- verified directly against this machine's python3
    /// before relying on it here. `body` is the Python source executed in
    /// place of the real worker's whole program.
    fn write_fake_worker(dir: &std::path::Path, body: &str) {
        fs::write(dir.join("nitro_worker.py"), body).unwrap();
    }

    #[tokio::test]
    async fn a_wedged_worker_is_evicted_from_state_after_a_timeout() {
        let dir = std::env::temp_dir().join(format!("nitrod-server-timeout-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        write_fixture_project_with_a_pending_change(&dir);
        // Reads exactly one command line (the RunTests command sent by
        // WarmWorker::run_tests) and then goes silent forever without ever
        // writing a response -- this is what a wedged worker process looks
        // like from the daemon's side.
        write_fake_worker(&dir, "import sys\nimport time\nsys.stdin.readline()\ntime.sleep(30)\n");

        let project_path = dir.to_string_lossy().to_string();
        let state: ProjectState = Arc::new(Mutex::new(HashMap::new()));

        let response =
            handle_run_with_timeout(&project_path, None, state.clone(), std::time::Duration::from_millis(300)).await;

        match response {
            ClientResponse::Error { message: e } => assert!(e.contains("timed out"), "expected a timeout error, got: {e}"),
            ClientResponse::RunResult(r) => panic!("expected a timeout Error response, got a RunResult: {r:?}"),
        }

        let locked = state.lock().await;
        assert!(
            !locked.contains_key(&PathBuf::from(&project_path)),
            "a timed-out worker must be evicted from state, not left poisoned for the next request"
        );
    }

    /// Sets up a git repo with two real, committed tests (`test_add`, `test_sub`)
    /// plus one *uncommitted* modification to `foo.py`, so the first call's diff
    /// is non-empty and both files are unknown to a fresh graph -- tripping the
    /// safety-invariant fallback (runs everything, which establishes real
    /// coverage for both tests against both files).
    fn write_fixture_project_with_two_tests(dir: &std::path::Path) {
        fs::create_dir_all(dir).unwrap();
        fs::write(dir.join("foo.py"), "def add(a, b):\n    return a + b\n\n\ndef sub(a, b):\n    return a - b\n").unwrap();
        fs::write(
            dir.join("test_foo.py"),
            "from foo import add, sub\n\ndef test_add():\n    assert add(1, 2) == 3\n\ndef test_sub():\n    assert sub(3, 1) == 2\n",
        )
        .unwrap();
        std::process::Command::new("git").args(["init", "-q"]).current_dir(dir).status().unwrap();
        std::process::Command::new("git").args(["config", "user.email", "t@t.com"]).current_dir(dir).status().unwrap();
        std::process::Command::new("git").args(["config", "user.name", "t"]).current_dir(dir).status().unwrap();
        std::process::Command::new("git").args(["add", "."]).current_dir(dir).status().unwrap();
        std::process::Command::new("git").args(["commit", "-q", "-m", "init"]).current_dir(dir).status().unwrap();
        fs::write(dir.join("foo.py"), "def add(a, b):\n    return a + b\n\n\ndef sub(a, b):\n    return a - b + 0\n").unwrap();
    }

    /// Bug 1's real end-to-end proof: `more-itertools`'s real commit history hit
    /// this exact shape (Task 11's smoke test) -- a test method the graph has
    /// coverage for gets deleted from the codebase, a later change touches a
    /// file that test used to cover, and the stale ID gets handed to pytest as
    /// an explicit node ID it can no longer resolve. Before this fix, pytest's
    /// USAGE_ERROR for that one unresolvable ID hard-failed the *entire* batch
    /// (all IDs in the selective run, not just the missing one), permanently,
    /// for every future run touching that file -- see `graph.rs`'s
    /// `prune_test` doc comment and `nitro_worker`'s `_collect_all_node_ids` for
    /// the mechanism this proves end-to-end here: a real fixture, a real
    /// deleted test, a real `handle_run_with_timeout` call, no fake worker.
    #[tokio::test]
    async fn a_deleted_test_self_heals_instead_of_hard_erroring_and_the_prune_persists_across_a_restart() {
        let dir = std::env::temp_dir().join(format!("nitrod-server-stale-id-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        write_fixture_project_with_two_tests(&dir);
        let project_path = dir.to_string_lossy().to_string();

        // First call: foo.py is unknown to a fresh graph, so the safety
        // invariant falls back to running everything -- which establishes real
        // coverage for BOTH test_add and test_sub against foo.py and
        // test_foo.py (both tests import from foo.py and execute lines in
        // test_foo.py itself).
        let first_state: ProjectState = Arc::new(Mutex::new(HashMap::new()));
        let first = handle_run_with_timeout(&project_path, None, first_state.clone(), std::time::Duration::from_secs(30)).await;
        match &first {
            ClientResponse::RunResult(r) => {
                assert!(r.fallback_reason.is_some(), "expected the first run to fall back: {r:?}");
                assert_eq!(r.passed, 2, "expected both real tests to pass on the first (fallback) run: {r:?}");
            }
            ClientResponse::Error { message: e } => panic!("expected a RunResult for the first (fallback) run, got error: {e}"),
        }

        // Delete test_sub from the actual codebase, uncommitted. test_foo.py is
        // now a changed file the graph already knows (both tests recorded
        // coverage against it in the first call), so the next call takes the
        // *selective* path with a batch that includes test_sub's now-nonexistent
        // ID alongside test_add's still-valid one.
        fs::write(dir.join("test_foo.py"), "from foo import add, sub\n\ndef test_add():\n    assert add(1, 2) == 3\n").unwrap();

        let second = handle_run_with_timeout(&project_path, None, first_state.clone(), std::time::Duration::from_secs(30)).await;
        match &second {
            ClientResponse::RunResult(r) => {
                assert_eq!(r.fallback_reason, None, "expected the selective path, not a fallback: {r:?}");
                assert_eq!(r.selected, 1, "expected only the surviving test_add to be selected/run: {r:?}");
                assert_eq!(r.passed, 1);
                assert_eq!(r.failed, 0);
            }
            ClientResponse::Error { message: e } => {
                panic!("a deleted test must self-heal into a clean RunResult, not surface as a hard error: {e}")
            }
        }

        // Direct, load-bearing proof that the prune reached disk: reload
        // `.nitro/graph.json` from scratch via the real `persist::load` (the
        // exact function the daemon uses on startup), independent of
        // `first_state`'s in-memory copy entirely, and confirm test_sub's ID
        // is gone from it. This check matters because the client-visible
        // `RunResult` from a THIRD call can't actually prove persistence on
        // its own: nitro_worker's own stale-ID recovery (see `_run_tests`)
        // means even a second call against an UNPRUNED persisted graph would
        // still self-heal and return an equally clean `RunResult` -- it would
        // just silently redo the failed-attempt-then-retry dance forever
        // instead of ever fixing the graph. Only inspecting the persisted
        // graph's actual contents distinguishes "healed once in memory" from
        // "healed durably."
        let reloaded = crate::persist::load(&dir);
        let reloaded_selection = reloaded.impacted_tests(&["test_foo.py".to_string()]);
        assert_eq!(
            reloaded_selection.test_ids,
            vec!["test_foo.py::test_add".to_string()],
            "the persisted graph.json must have test_sub's stale ID pruned, not just the in-memory copy: {reloaded_selection:?}"
        );
        assert_eq!(reloaded_selection.fallback_reason, None);

        // Third call: a brand-new, empty ProjectState -- simulates a daemon
        // restart, reloading from the now-confirmed-pruned `.nitro/graph.json`.
        // Sanity-checks that the client-visible behavior after a real restart
        // is exactly what the direct persisted-graph check above predicts:
        // the selective path, selecting only the one surviving test.
        let second_daemon_state: ProjectState = Arc::new(Mutex::new(HashMap::new()));
        let third =
            handle_run_with_timeout(&project_path, None, second_daemon_state.clone(), std::time::Duration::from_secs(30)).await;
        match third {
            ClientResponse::RunResult(r) => {
                assert_eq!(r.fallback_reason, None, "expected the selective path after reload, not a fallback: {r:?}");
                assert_eq!(r.selected, 1, "the pruned test_sub ID must not resurface after a simulated restart: {r:?}");
                assert_eq!(r.passed, 1);
            }
            ClientResponse::Error { message: e } => panic!(
                "the prune must persist across a restart -- a second occurrence must not need to self-heal again, got error: {e}"
            ),
        }
    }

    #[tokio::test]
    async fn a_dead_worker_is_evicted_from_state_after_a_failed_run() {
        let dir = std::env::temp_dir().join(format!("nitrod-server-dead-worker-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        write_fixture_project_with_a_pending_change(&dir);
        // Reads exactly one command line and then exits immediately, closing
        // its stdout -- WarmWorker::run_tests's read_line sees EOF and
        // returns Err (via `bail!`), which is the "worker process died"
        // path, not a timeout.
        write_fake_worker(&dir, "import sys\nsys.stdin.readline()\nsys.exit(0)\n");

        let project_path = dir.to_string_lossy().to_string();
        let state: ProjectState = Arc::new(Mutex::new(HashMap::new()));

        // Generous timeout here: this test is about a fast process death, not
        // slowness, so it must not race with or depend on the timeout path.
        let response =
            handle_run_with_timeout(&project_path, None, state.clone(), std::time::Duration::from_secs(10)).await;

        match response {
            ClientResponse::Error { message: e } => assert!(e.contains("worker run failed"), "expected a worker-run-failed error, got: {e}"),
            ClientResponse::RunResult(r) => panic!("expected an Error response, got a RunResult: {r:?}"),
        }

        let locked = state.lock().await;
        assert!(
            !locked.contains_key(&PathBuf::from(&project_path)),
            "a dead worker must be evicted from state, not left poisoned for the next request"
        );
    }
}
