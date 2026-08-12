use crate::pool::{PoolConfig, WorkerPool};
use crate::run::{self, RunPlan};
use anyhow::Result;
use nitro_core::graph::DependencyGraph;
use nitro_core::protocol::{ClientRequest, ClientResponse};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::Mutex;

/// One warm worker pool + one dependency graph per project the daemon has been
/// asked about -- a single daemon process can serve multiple projects over its
/// lifetime.
///
/// The pool starts as exactly one warm worker (the process the daemon has always
/// had) and grows on demand, only for selections large enough to earn the extra
/// processes. See `crate::pool` for the sizing rules and for why a fallback
/// "run everything" run always stays on the primary worker.
type ProjectState = Arc<Mutex<HashMap<PathBuf, (WorkerPool, DependencyGraph)>>>;

/// Ceiling on a single worker round trip. The worker's own `read_line` has no
/// timeout of its own (see Task 6), so a wedged Python subprocess would
/// otherwise hang a client's `Run` request forever with no way to know
/// anything went wrong. This bounds that at the server boundary instead.
///
/// `pub` so `nitro-cli`'s one-shot CI path (`nitro run --no-daemon`) applies
/// the same ceiling to its own worker call instead of picking its own number.
pub const WORKER_RUN_TIMEOUT: Duration = Duration::from_secs(120);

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
        ClientRequest::Run {
            project_path,
            base_ref,
            ..
        } => handle_run(&project_path, base_ref.as_deref(), state).await,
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
async fn handle_run(
    project_path: &str,
    base_ref: Option<&str>,
    state: ProjectState,
) -> ClientResponse {
    handle_run_with_timeout(project_path, base_ref, state, WORKER_RUN_TIMEOUT).await
}

/// Runs one request through the real daemon-path logic
/// (`handle_run_with_timeout`) against a brand-new, empty in-memory
/// `ProjectState` -- i.e. exactly as if this were the first request a freshly
/// started (or just-restarted) daemon received for this project, loading
/// whatever `.nitro/graph.json` already exists on disk via `persist::load`
/// the same way `handle_run_with_timeout` always has (see
/// `the_graph_survives_a_simulated_daemon_restart` below for the same
/// pattern used in-crate).
///
/// `pub` -- not test-gated -- specifically so OTHER crates can call the real
/// daemon path in-process without a Unix socket. Its one known caller today
/// is `nitro-cli`'s interchangeability test, which needs to prove that a
/// `.nitro/graph.json` produced by the one-shot `nitro run --no-daemon` path
/// is read and interpreted identically by this path, and vice versa -- see
/// `nitrod::run`'s module doc for why that must hold.
pub async fn run_once_for_interop_testing(
    project_path: &str,
    base_ref: Option<&str>,
) -> ClientResponse {
    let state: ProjectState = Arc::new(Mutex::new(HashMap::new()));
    handle_run_with_timeout(project_path, base_ref, state, WORKER_RUN_TIMEOUT).await
}

/// Kept at its original signature so every existing caller and test is unchanged;
/// it now supplies the production pool configuration. Tests that need to pin
/// single-worker versus pooled execution against each other call
/// `handle_run_with_config` directly rather than reaching for an environment
/// variable, which two tests running concurrently in one process would race on.
async fn handle_run_with_timeout(
    project_path: &str,
    base_ref: Option<&str>,
    state: ProjectState,
    worker_timeout: Duration,
) -> ClientResponse {
    handle_run_with_config(
        project_path,
        base_ref,
        state,
        worker_timeout,
        PoolConfig::from_env(),
    )
    .await
}

async fn handle_run_with_config(
    project_path: &str,
    base_ref: Option<&str>,
    state: ProjectState,
    worker_timeout: Duration,
    pool_config: PoolConfig,
) -> ClientResponse {
    let path = PathBuf::from(project_path);

    // The scan happens here, before the state lock and before any worker is
    // spawned, for two reasons. It needs no graph, so there's no reason to hold the
    // lock across it; and it keeps the "not a git repository" failure landing in the
    // same place, with the same message, as it did before this was factored out into
    // `run::scan_changes` -- git fails for `ls-files` outside a repo exactly as it
    // does for `diff`. See `run`'s module doc for why this scan/select split is
    // shared with `nitro-cli`'s one-shot CI path rather than reimplemented there.
    let scan = match run::scan_changes(&path, base_ref) {
        Ok(s) => s,
        Err(e) => {
            return ClientResponse::Error {
                message: format!("failed to compute changed files: {e}"),
            }
        }
    };

    let mut state = state.lock().await;
    if !state.contains_key(&path) {
        let pool = match WorkerPool::spawn(&path).await {
            Ok(p) => p,
            Err(e) => {
                return ClientResponse::Error {
                    message: format!("failed to start worker: {e}"),
                }
            }
        };
        state.insert(path.clone(), (pool, crate::persist::load(&path)));
    }
    let (pool, graph) = state.get_mut(&path).unwrap();

    // NOTE: the brief's reference implementation here also forced test_ids to
    // None (i.e. "run everything") whenever `files.is_empty() &&
    // graph.known_files().is_empty()`, framed as covering "the very first run
    // ever, when the graph has no data at all". That's wrong on its own
    // terms: `graph.impacted_tests(&[])` already returns an empty selection
    // with `fallback_reason: None` for zero changed files regardless of graph
    // state (see nitro-core's own
    // `no_changed_files_at_all_selects_nothing_and_does_not_fall_back` test),
    // and the safety invariant's fallback path is already fully handled by
    // `RunPlan::Fallback` below (an empty graph plus a real changed file trips
    // the graph's own unknown-file fallback). The extra clause made a fresh
    // project's first *no-op* request (zero git diff) run the whole suite
    // anyway, which is exactly what this task's own test
    // (`a_client_run_request_gets_a_run_result_back`) asserts must NOT
    // happen: `selected` must be 0 with no fallback when nothing changed.
    // Dropped for that reason.
    let selection = run::select(&scan, graph);
    let (test_ids, fallback_reason) = match run::plan(selection) {
        RunPlan::NothingToRun => return run::nothing_to_run(&path, graph, scan.scanned_hashes()),
        RunPlan::Fallback(reason) => (None, Some(reason)),
        RunPlan::Selective(ids) => (Some(ids), None),
    };

    // Bind the timeout's result before matching on it (rather than matching on
    // the awaited expression directly) so the `pool`/`graph` borrows end
    // here, before the error arms below need to mutate `state` again.
    //
    // The timeout still covers exactly one client-visible run, as it always has:
    // a pooled run dispatches all its partitions and then collects all their
    // replies inside this single future, so the whole parallel batch is bounded
    // by the same ceiling a sequential batch was -- which is the right comparison,
    // since the pool exists to make that batch finish sooner, not to be allowed
    // longer.
    let timeout_result =
        tokio::time::timeout(worker_timeout, pool.run_tests(test_ids, &pool_config)).await;

    let worker_response = match timeout_result {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => {
            // The worker call completed (no timeout) but returned an error --
            // e.g. the process died and `recv_response`'s `read_line` hit EOF.
            // That process is gone or in an unknown state either way, so
            // leaving it in `state` would make every subsequent request for
            // this project fail the same way forever, with no way to recover
            // short of restarting the whole daemon. Evict it so the next
            // request spawns a fresh worker instead -- same reasoning as the
            // timeout arm below: losing this project's accumulated graph
            // coverage here is safe, since the safety invariant just makes
            // the next request over-select rather than under-select.
            //
            // Evicting removes the whole POOL, not just the worker that failed.
            // A pooled run has already written a command to every worker before
            // it reads any reply, so once one of them errors the others may each
            // still be holding an unread response; keeping any of them would risk
            // that stale reply being read as the answer to a later run. Whether a
            // given sibling is really contaminated isn't worth reasoning about
            // per-worker: respawning is cheap and being wrong means reporting one
            // run's results as another's.
            state.remove(&path);
            return ClientResponse::Error {
                message: format!("worker run failed: {e}"),
            };
        }
        Err(_) => {
            // The call was cancelled mid-flight, but the underlying processes
            // are still running and may write their responses later. Leaving
            // this pool in `state` would let the next request for this
            // project send a new command and then read that stale response
            // instead -- silently reporting results for a run that never
            // happened. Evict it so the next request spawns a fresh pool;
            // losing this project's accumulated graph coverage is safe, since
            // the safety invariant just makes the next request over-select
            // rather than under-select. Every worker in a pooled run was given a
            // command before any reply was read, so all of them are equally
            // suspect and the whole pool goes.
            //
            // Dropping the pool now also kills the wedged `python -m nitro_worker`
            // processes rather than orphaning them: `WarmWorker::spawn` sets
            // `kill_on_drop(true)`. That was previously flagged here as a
            // follow-up (the process leaked until the daemon exited), and pooling
            // made it worth closing, since one eviction can now discard several
            // processes at once.
            state.remove(&path);
            return ClientResponse::Error {
                message: format!(
                    "worker run timed out after {}s -- the nitro_worker process may be wedged",
                    worker_timeout.as_secs()
                ),
            };
        }
    };

    // Prune, record, persist, and build the final response -- exactly the same
    // way `nitro-cli`'s one-shot CI path does for its own `WorkerResponse`. See
    // `run::apply_run_result`'s doc for why this is factored out rather than
    // inlined here a second time.
    run::apply_run_result(
        &path,
        graph,
        worker_response,
        scan.scanned_hashes(),
        fallback_reason,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use nitro_core::protocol::{ClientRequest, ClientResponse, RunSummary};
    use std::fs;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::UnixStream;

    #[tokio::test]
    async fn a_client_run_request_gets_a_run_result_back() {
        let dir = std::env::temp_dir().join(format!("nitrod-server-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("foo.py"), "def add(a, b):\n    return a + b\n").unwrap();
        fs::write(
            dir.join("test_foo.py"),
            "from foo import add\n\ndef test_add():\n    assert add(1, 2) == 3\n",
        )
        .unwrap();
        // A git repo with everything committed and nothing modified afterwards.
        // Under the hash-based no-`--base-ref` path this is NOT "nothing changed":
        // nitro has never run here, so there is no `.nitro/graph.json` and no
        // recorded hash for any file, and a file with no recorded hash counts as
        // changed by design (the brief's constraint 1 -- absence of a baseline is
        // "unknown", which must reach `impacted_tests` and trip its fallback).
        // So the FIRST request runs everything, and the "no changed files ->
        // select nothing" property is asserted on the second request below, where
        // it now lives: once nitro has run and recorded the tree, an untouched
        // tree really does select nothing.
        std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(&dir)
            .status()
            .unwrap();
        std::process::Command::new("git")
            .args(["config", "user.email", "t@t.com"])
            .current_dir(&dir)
            .status()
            .unwrap();
        std::process::Command::new("git")
            .args(["config", "user.name", "t"])
            .current_dir(&dir)
            .status()
            .unwrap();
        std::process::Command::new("git")
            .args(["add", "."])
            .current_dir(&dir)
            .status()
            .unwrap();
        std::process::Command::new("git")
            .args(["commit", "-q", "-m", "init"])
            .current_dir(&dir)
            .status()
            .unwrap();

        let socket_path = dir.join("nitrod.sock");
        let socket_path_clone = socket_path.clone();
        tokio::spawn(async move {
            serve(&socket_path_clone).await.unwrap();
        });
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;

        // First request: nitro has never seen this project, so every file is
        // unknown, the safety-invariant fallback fires and the whole suite runs.
        match send_run_request(&socket_path, &dir).await {
            ClientResponse::RunResult(summary) => {
                assert!(
                    summary.fallback_reason.is_some(),
                    "nitro has no recorded hashes for this project yet, so every file is unknown and the first run must fall back: {summary:?}"
                );
                assert_eq!(
                    summary.passed, 1,
                    "the fallback run should have actually run the one real test: {summary:?}"
                );
            }
            ClientResponse::Error { message: e } => panic!("expected RunResult, got error: {e}"),
        }

        // Second request, with nothing touched in between: this is where "no
        // changed files -> select nothing, and don't fall back" now lives. It is
        // the steady state an agent loop spends most of its time in, and the
        // property this test has always been about.
        match send_run_request(&socket_path, &dir).await {
            ClientResponse::RunResult(summary) => {
                assert_eq!(
                    summary.selected, 0,
                    "nothing changed since the first run, so nothing may be selected: {summary:?}"
                );
                assert_eq!(summary.fallback_reason, None);
            }
            ClientResponse::Error { message: e } => panic!("expected RunResult, got error: {e}"),
        }
    }

    async fn send_run_request(
        socket_path: &std::path::Path,
        project_dir: &std::path::Path,
    ) -> ClientResponse {
        let mut stream = UnixStream::connect(socket_path)
            .await
            .expect("should connect to daemon socket");
        let request = ClientRequest::Run {
            project_path: project_dir.to_string_lossy().to_string(),
            base_ref: None,
            verbose: false,
        };
        let mut line = serde_json::to_string(&request).unwrap();
        line.push('\n');
        stream.write_all(line.as_bytes()).await.unwrap();

        let mut buf = vec![0u8; 8192];
        let n = stream.read(&mut buf).await.unwrap();
        serde_json::from_slice(&buf[..n]).unwrap()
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
        let dir =
            std::env::temp_dir().join(format!("nitrod-server-error-test-{}", std::process::id()));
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

        let mut stream = UnixStream::connect(&socket_path)
            .await
            .expect("should connect to daemon socket");
        let request = ClientRequest::Run {
            project_path: dir.to_string_lossy().to_string(),
            base_ref: None,
            verbose: false,
        };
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

        let response: ClientResponse = serde_json::from_slice(&buf[..n])
            .expect("the bytes read off the socket must parse as a valid ClientResponse");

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
        let dir = std::env::temp_dir().join(format!(
            "nitrod-server-collect-fail-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        write_fixture_project_with_a_pending_change(&dir);

        let project_path = dir.to_string_lossy().to_string();
        let state: ProjectState = Arc::new(Mutex::new(HashMap::new()));

        // First call: foo.py is unknown to a fresh graph, so the safety invariant
        // falls back to running everything -- which also establishes real
        // coverage for foo.py/test_foo.py against the real nitro_worker, needed
        // so the second call below takes the *selective* path instead of another
        // fallback.
        let first = handle_run_with_timeout(
            &project_path,
            None,
            state.clone(),
            std::time::Duration::from_secs(30),
        )
        .await;
        match &first {
            ClientResponse::RunResult(r) => assert!(
                r.fallback_reason.is_some(),
                "expected the first run to fall back: {r:?}"
            ),
            ClientResponse::Error { message: e } => {
                panic!("expected a RunResult for the first (fallback) run, got error: {e}")
            }
        }

        // Introduce a genuine SyntaxError in foo.py -- `//` is not a Python
        // comment (it's the floor-division operator). The next diff still shows
        // foo.py as changed, and the graph now has coverage for it from the first
        // call, so this triggers the *selective* path (worker.run_tests(Some(ids))),
        // not another fallback -- but pytest can't even collect the module that
        // imports it.
        fs::write(
            dir.join("foo.py"),
            "def add(a, b):\n    return a + b\n// not a comment\n",
        )
        .unwrap();

        let second = handle_run_with_timeout(
            &project_path,
            None,
            state.clone(),
            std::time::Duration::from_secs(30),
        )
        .await;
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
        let dir =
            std::env::temp_dir().join(format!("nitrod-server-restart-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        write_fixture_project_with_a_pending_change(&dir);
        let project_path = dir.to_string_lossy().to_string();

        // "Daemon instance #1": foo.py is unknown to a fresh graph, so the safety
        // invariant falls back to running everything -- which also establishes real
        // coverage for foo.py/test_foo.py and, per this task's wiring, persists it to
        // `.nitro/graph.json` after the run.
        let first_daemon_state: ProjectState = Arc::new(Mutex::new(HashMap::new()));
        let first = handle_run_with_timeout(
            &project_path,
            None,
            first_daemon_state.clone(),
            std::time::Duration::from_secs(30),
        )
        .await;
        match &first {
            ClientResponse::RunResult(r) => assert!(
                r.fallback_reason.is_some(),
                "expected the first run to fall back: {r:?}"
            ),
            ClientResponse::Error { message: e } => {
                panic!("expected a RunResult for the first (fallback) run, got error: {e}")
            }
        }

        // Edit foo.py again. Under the hash-based no-`--base-ref` path, run 1
        // recorded the whole tree's hashes, so an untouched tree would now
        // correctly select nothing and this test would prove nothing -- it needs a
        // real, fresh change to a file the graph knows, which is exactly what this
        // is. (Before the hash-based change, the fixture's original uncommitted
        // edit kept re-appearing in every `git diff` forever, which is the growth
        // bug itself; this test was relying on it.)
        fs::write(
            dir.join("foo.py"),
            "def add(a, b):\n    return a + b + 0 + 0\n",
        )
        .unwrap();

        // "Daemon instance #2": a brand-new, empty `ProjectState` -- nothing carried
        // over in memory, simulating the daemon process having been killed and
        // relaunched. If the graph did NOT survive the restart, foo.py would be
        // unknown to this fresh state's graph and this would fall back again,
        // exactly like the first call did.
        let second_daemon_state: ProjectState = Arc::new(Mutex::new(HashMap::new()));
        let second = handle_run_with_timeout(
            &project_path,
            None,
            second_daemon_state.clone(),
            std::time::Duration::from_secs(30),
        )
        .await;
        match second {
            ClientResponse::RunResult(r) => {
                assert_eq!(
                    r.fallback_reason, None,
                    "the graph should have been reloaded from disk after the simulated restart, so foo.py is a known file and this must take the selective path, not fall back again: {r:?}"
                );
                assert!(
                    r.selected >= 1,
                    "expected at least the test covering foo.py to be selected: {r:?}"
                );
            }
            ClientResponse::Error { message: e } => {
                panic!("expected a RunResult for the post-restart run, got error: {e}")
            }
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
        fs::write(
            dir.join("test_foo.py"),
            "from foo import add\n\ndef test_add():\n    assert add(1, 2) == 3\n",
        )
        .unwrap();
        std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(dir)
            .status()
            .unwrap();
        std::process::Command::new("git")
            .args(["config", "user.email", "t@t.com"])
            .current_dir(dir)
            .status()
            .unwrap();
        std::process::Command::new("git")
            .args(["config", "user.name", "t"])
            .current_dir(dir)
            .status()
            .unwrap();
        std::process::Command::new("git")
            .args(["add", "."])
            .current_dir(dir)
            .status()
            .unwrap();
        std::process::Command::new("git")
            .args(["commit", "-q", "-m", "init"])
            .current_dir(dir)
            .status()
            .unwrap();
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
        let dir =
            std::env::temp_dir().join(format!("nitrod-server-timeout-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        write_fixture_project_with_a_pending_change(&dir);
        // Reads exactly one command line (the RunTests command sent by
        // WarmWorker::run_tests) and then goes silent forever without ever
        // writing a response -- this is what a wedged worker process looks
        // like from the daemon's side.
        write_fake_worker(
            &dir,
            "import sys\nimport time\nsys.stdin.readline()\ntime.sleep(30)\n",
        );

        let project_path = dir.to_string_lossy().to_string();
        let state: ProjectState = Arc::new(Mutex::new(HashMap::new()));

        let response = handle_run_with_timeout(
            &project_path,
            None,
            state.clone(),
            std::time::Duration::from_millis(300),
        )
        .await;

        match response {
            ClientResponse::Error { message: e } => assert!(
                e.contains("timed out"),
                "expected a timeout error, got: {e}"
            ),
            ClientResponse::RunResult(r) => {
                panic!("expected a timeout Error response, got a RunResult: {r:?}")
            }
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
        fs::write(
            dir.join("foo.py"),
            "def add(a, b):\n    return a + b\n\n\ndef sub(a, b):\n    return a - b\n",
        )
        .unwrap();
        fs::write(
            dir.join("test_foo.py"),
            "from foo import add, sub\n\ndef test_add():\n    assert add(1, 2) == 3\n\ndef test_sub():\n    assert sub(3, 1) == 2\n",
        )
        .unwrap();
        std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(dir)
            .status()
            .unwrap();
        std::process::Command::new("git")
            .args(["config", "user.email", "t@t.com"])
            .current_dir(dir)
            .status()
            .unwrap();
        std::process::Command::new("git")
            .args(["config", "user.name", "t"])
            .current_dir(dir)
            .status()
            .unwrap();
        std::process::Command::new("git")
            .args(["add", "."])
            .current_dir(dir)
            .status()
            .unwrap();
        std::process::Command::new("git")
            .args(["commit", "-q", "-m", "init"])
            .current_dir(dir)
            .status()
            .unwrap();
        fs::write(
            dir.join("foo.py"),
            "def add(a, b):\n    return a + b\n\n\ndef sub(a, b):\n    return a - b + 0\n",
        )
        .unwrap();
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
    async fn a_deleted_test_self_heals_instead_of_hard_erroring_and_the_prune_persists_across_a_restart(
    ) {
        let dir = std::env::temp_dir().join(format!(
            "nitrod-server-stale-id-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        write_fixture_project_with_two_tests(&dir);
        let project_path = dir.to_string_lossy().to_string();

        // First call: foo.py is unknown to a fresh graph, so the safety
        // invariant falls back to running everything -- which establishes real
        // coverage for BOTH test_add and test_sub against foo.py and
        // test_foo.py (both tests import from foo.py and execute lines in
        // test_foo.py itself).
        let first_state: ProjectState = Arc::new(Mutex::new(HashMap::new()));
        let first = handle_run_with_timeout(
            &project_path,
            None,
            first_state.clone(),
            std::time::Duration::from_secs(30),
        )
        .await;
        match &first {
            ClientResponse::RunResult(r) => {
                assert!(
                    r.fallback_reason.is_some(),
                    "expected the first run to fall back: {r:?}"
                );
                assert_eq!(
                    r.passed, 2,
                    "expected both real tests to pass on the first (fallback) run: {r:?}"
                );
            }
            ClientResponse::Error { message: e } => {
                panic!("expected a RunResult for the first (fallback) run, got error: {e}")
            }
        }

        // Delete test_sub from the actual codebase, uncommitted. test_foo.py is
        // now a changed file the graph already knows (both tests recorded
        // coverage against it in the first call), so the next call takes the
        // *selective* path with a batch that includes test_sub's now-nonexistent
        // ID alongside test_add's still-valid one.
        fs::write(
            dir.join("test_foo.py"),
            "from foo import add, sub\n\ndef test_add():\n    assert add(1, 2) == 3\n",
        )
        .unwrap();

        let second = handle_run_with_timeout(
            &project_path,
            None,
            first_state.clone(),
            std::time::Duration::from_secs(30),
        )
        .await;
        match &second {
            ClientResponse::RunResult(r) => {
                assert_eq!(
                    r.fallback_reason, None,
                    "expected the selective path, not a fallback: {r:?}"
                );
                assert_eq!(
                    r.selected, 1,
                    "expected only the surviving test_add to be selected/run: {r:?}"
                );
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

        // Touch test_foo.py again so the third call has a real change to react to.
        // Run 2 recorded the tree's hashes, so without this the post-restart call
        // would correctly select nothing and prove nothing about the prune.
        fs::write(
            dir.join("test_foo.py"),
            "from foo import add, sub\n\ndef test_add():\n    assert add(1, 2) == 3\n\n# touched again\n",
        )
        .unwrap();

        // Third call: a brand-new, empty ProjectState -- simulates a daemon
        // restart, reloading from the now-confirmed-pruned `.nitro/graph.json`.
        // Sanity-checks that the client-visible behavior after a real restart
        // is exactly what the direct persisted-graph check above predicts:
        // the selective path, selecting only the one surviving test.
        let second_daemon_state: ProjectState = Arc::new(Mutex::new(HashMap::new()));
        let third = handle_run_with_timeout(
            &project_path,
            None,
            second_daemon_state.clone(),
            std::time::Duration::from_secs(30),
        )
        .await;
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

    /// Two genuinely independent modules, each with its own test file, all
    /// committed clean. Independent so that a change to one has no legitimate
    /// reason to select the other's test -- which is what makes "did the second
    /// invocation still select the first invocation's tests?" a meaningful
    /// question.
    fn write_fixture_project_with_two_independent_modules(dir: &std::path::Path) {
        fs::create_dir_all(dir).unwrap();
        fs::write(dir.join("foo.py"), "def add(a, b):\n    return a + b\n").unwrap();
        fs::write(
            dir.join("test_foo.py"),
            "from foo import add\n\ndef test_add():\n    assert add(1, 2) == 3\n",
        )
        .unwrap();
        fs::write(dir.join("bar.py"), "def mul(a, b):\n    return a * b\n").unwrap();
        fs::write(
            dir.join("test_bar.py"),
            "from bar import mul\n\ndef test_mul():\n    assert mul(2, 3) == 6\n",
        )
        .unwrap();
        std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(dir)
            .status()
            .unwrap();
        std::process::Command::new("git")
            .args(["config", "user.email", "t@t.com"])
            .current_dir(dir)
            .status()
            .unwrap();
        std::process::Command::new("git")
            .args(["config", "user.name", "t"])
            .current_dir(dir)
            .status()
            .unwrap();
        std::process::Command::new("git")
            .args(["add", "."])
            .current_dir(dir)
            .status()
            .unwrap();
        std::process::Command::new("git")
            .args(["commit", "-q", "-m", "init"])
            .current_dir(dir)
            .status()
            .unwrap();
    }

    /// THE REGRESSION TEST for the selection-scope growth bug.
    ///
    /// A realistic agent session: several `nitro run` invocations with NO commits
    /// between them, each preceded by an edit to a different file. Before this fix
    /// the changed-files list was `git diff --name-only` against the index, and the
    /// index does not advance without a commit -- so invocation N's list was a
    /// superset of invocation N-1's, and nitro selected strictly more tests the
    /// longer the session ran. That is what made it benchmark slower than
    /// pytest-testmon, which compares against its own fingerprints instead.
    ///
    /// The load-bearing assertion is on the THIRD invocation: after touching only
    /// `bar.py`, `test_foo.py::test_add` -- selected by the second invocation for
    /// the second invocation's own edit -- must be gone from the selection. The
    /// test also asserts, in the same breath, that plain `git diff` at that exact
    /// moment still reports BOTH files, so the contrast being fixed is pinned by
    /// the test rather than merely described in a comment.
    ///
    /// Which test ran is established by making the third edit a *failing* one:
    /// `RunSummary::failures` then carries the node ID, so "only one test ran" and
    /// "the one that ran was bar's" are both proven, not inferred from a count.
    #[tokio::test]
    async fn selection_scope_does_not_grow_across_a_multi_invocation_session_with_no_commits() {
        let dir = std::env::temp_dir().join(format!(
            "nitrod-server-scope-growth-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        write_fixture_project_with_two_independent_modules(&dir);
        let project_path = dir.to_string_lossy().to_string();

        // One long-lived daemon state for the whole session, as a real agent
        // session has.
        let state: ProjectState = Arc::new(Mutex::new(HashMap::new()));
        let timeout = std::time::Duration::from_secs(30);

        // Invocation 1: nitro has never run here, so every file is unknown, the
        // safety fallback fires and both tests run. This is also what establishes
        // the coverage the selective invocations below depend on.
        match handle_run_with_timeout(&project_path, None, state.clone(), timeout).await {
            ClientResponse::RunResult(r) => {
                assert!(
                    r.fallback_reason.is_some(),
                    "the first-ever run must fall back: {r:?}"
                );
                assert_eq!(
                    r.passed, 2,
                    "the fallback run must have actually run both tests: {r:?}"
                );
            }
            ClientResponse::Error { message: e } => {
                panic!("expected a RunResult for invocation 1, got error: {e}")
            }
        }

        // Invocation 2: edit foo.py only. No `git add`, no commit -- exactly what
        // an agent does mid-task.
        fs::write(dir.join("foo.py"), "def add(a, b):\n    return a + b + 0\n").unwrap();
        match handle_run_with_timeout(&project_path, None, state.clone(), timeout).await {
            ClientResponse::RunResult(r) => {
                assert_eq!(
                    r.fallback_reason, None,
                    "foo.py is a known file, so this must take the selective path: {r:?}"
                );
                assert_eq!(
                    r.selected, 1,
                    "only foo.py changed, so only its test may run: {r:?}"
                );
                assert_eq!(r.passed, 1);
            }
            ClientResponse::Error { message: e } => {
                panic!("expected a RunResult for invocation 2, got error: {e}")
            }
        }

        // Invocation 3: edit bar.py only -- and break it, so the test that runs
        // identifies itself in `failures`. foo.py is still modified relative to the
        // index (never staged, never committed, never reverted), so the OLD
        // mechanism would report both files here.
        fs::write(dir.join("bar.py"), "def mul(a, b):\n    return a * b + 1\n").unwrap();

        let git_diff = nitro_core::diff::changed_files(&dir, None).unwrap();
        assert!(
            git_diff.contains(&"foo.py".to_string()) && git_diff.contains(&"bar.py".to_string()),
            "the growth this test exists to fix must still be visible in git's own answer at this point -- \
             `git diff --name-only` should report BOTH invocation 2's and invocation 3's edits, got {git_diff:?}"
        );

        match handle_run_with_timeout(&project_path, None, state.clone(), timeout).await {
            ClientResponse::RunResult(r) => {
                assert_eq!(
                    r.fallback_reason, None,
                    "bar.py is a known file, so this must take the selective path: {r:?}"
                );
                assert_eq!(
                    r.selected, 1,
                    "THE BUG: the third invocation must select only what the third invocation changed. \
                     Selecting 2 here means foo.py's edit from invocation 2 is still in the changed set, \
                     i.e. the scope is still growing across the session: {r:?}"
                );
                assert_eq!(
                    r.failed, 1,
                    "the deliberately-broken bar test should be the one that ran and failed: {r:?}"
                );
                assert_eq!(r.failures.len(), 1);
                assert_eq!(
                    r.failures[0].id,
                    "test_bar.py::test_mul",
                    "the single selected test must be bar's, proving foo's test was NOT re-selected for an edit \
                     that was already tested in invocation 2: {r:?}"
                );
            }
            ClientResponse::Error { message: e } => {
                panic!("expected a RunResult for invocation 3, got error: {e}")
            }
        }
    }

    /// THE SAFETY INVARIANT, under the new hash-based mechanism specifically.
    ///
    /// The danger in replacing "what does git say changed" with "what differs from
    /// the hashes I recorded" is that a file with no recorded hash could be read as
    /// "no baseline, therefore nothing to compare, therefore not changed" -- which
    /// would silently suppress `impacted_tests`'s unknown-file fallback for exactly
    /// the files that most need it. A brand-new file must instead count as changed
    /// precisely BECAUSE nitro has never hashed it.
    ///
    /// This deliberately reaches steady state first (run once, hashes recorded,
    /// then a no-op run proving the tree really is settled) so the fallback on the
    /// third run can only be caused by the new file itself. And the new file is
    /// never `git add`ed, which doubles this up as the empirical proof that the
    /// new mechanism closes the untracked-file gap the old one had: the same
    /// assertion checks that plain `git diff` does not see it at all.
    #[tokio::test]
    async fn a_file_nitro_has_never_hashed_before_still_trips_the_safety_fallback() {
        let dir = std::env::temp_dir().join(format!(
            "nitrod-server-new-file-fallback-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        write_fixture_project_with_two_independent_modules(&dir);
        let project_path = dir.to_string_lossy().to_string();

        let state: ProjectState = Arc::new(Mutex::new(HashMap::new()));
        let timeout = std::time::Duration::from_secs(30);

        // Run 1: first-ever run, everything unknown, fallback, hashes recorded.
        match handle_run_with_timeout(&project_path, None, state.clone(), timeout).await {
            ClientResponse::RunResult(r) => assert!(
                r.fallback_reason.is_some(),
                "the first-ever run must fall back: {r:?}"
            ),
            ClientResponse::Error { message: e } => {
                panic!("expected a RunResult for run 1, got error: {e}")
            }
        }

        // Run 2: nothing touched. Establishes that the tree is genuinely settled,
        // so run 3's fallback can only be attributable to the new file.
        match handle_run_with_timeout(&project_path, None, state.clone(), timeout).await {
            ClientResponse::RunResult(r) => {
                assert_eq!(
                    r.selected, 0,
                    "nothing changed, so nothing may be selected: {r:?}"
                );
                assert_eq!(
                    r.fallback_reason, None,
                    "a settled tree must not fall back: {r:?}"
                );
            }
            ClientResponse::Error { message: e } => {
                panic!("expected a RunResult for run 2, got error: {e}")
            }
        }

        // A brand-new file, never `git add`ed -- an agent writing a new helper or a
        // new test file and immediately re-running.
        fs::write(dir.join("helpers.py"), "def helper():\n    return 42\n").unwrap();

        let git_diff = nitro_core::diff::changed_files(&dir, None).unwrap();
        assert!(
            !git_diff.contains(&"helpers.py".to_string()),
            "documents the gap the hash scan closes: plain `git diff --name-only` never reports an untracked \
             file, so before this fix nitro was blind to a newly created file until it was staged, got {git_diff:?}"
        );

        match handle_run_with_timeout(&project_path, None, state.clone(), timeout).await {
            ClientResponse::RunResult(r) => {
                let reason = r.fallback_reason.clone().unwrap_or_else(|| {
                    panic!(
                        "a file nitro has never hashed before has no coverage data and MUST trip the \
                         safety-invariant fallback -- having no prior hash to compare against is what makes it \
                         unknown, not a reason to skip it: {r:?}"
                    )
                });
                assert!(
                    reason.contains("helpers.py"),
                    "the fallback must name the file that caused it: {reason}"
                );
                assert_eq!(
                    r.passed, 2,
                    "the fallback must actually run every known test: {r:?}"
                );
            }
            ClientResponse::Error { message: e } => {
                panic!("expected a RunResult for run 3, got error: {e}")
            }
        }
    }

    /// The daemon-level half of the detection-parity fix: a monorepo whose nitro
    /// project is `backend/`, with a sibling `shared/` its tests may well import.
    ///
    /// The old repository-wide `git diff` meant an edit anywhere in the repo showed
    /// up as a changed file, and (being repo-root-relative) never matched a
    /// `known_files` key, so it tripped the safety fallback. A scan anchored at the
    /// project directory would see only `backend/`, so that edit would produce zero
    /// changed files and the run would report a clean "nothing to do" -- a silent
    /// skip where there used to be a fallback. This asserts the fallback survives,
    /// end to end, through the real graph and a real worker.
    #[tokio::test]
    async fn an_edit_outside_the_project_directory_still_trips_the_safety_fallback() {
        let root = std::env::temp_dir().join(format!(
            "nitrod-server-monorepo-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let project = root.join("backend");
        fs::create_dir_all(&project).unwrap();
        fs::create_dir_all(root.join("shared")).unwrap();
        fs::write(project.join("foo.py"), "def add(a, b):\n    return a + b\n").unwrap();
        fs::write(
            project.join("test_foo.py"),
            "from foo import add\n\ndef test_add():\n    assert add(1, 2) == 3\n",
        )
        .unwrap();
        fs::write(root.join("shared").join("lib.py"), "SHARED = 1\n").unwrap();
        std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(&root)
            .status()
            .unwrap();
        std::process::Command::new("git")
            .args(["config", "user.email", "t@t.com"])
            .current_dir(&root)
            .status()
            .unwrap();
        std::process::Command::new("git")
            .args(["config", "user.name", "t"])
            .current_dir(&root)
            .status()
            .unwrap();
        std::process::Command::new("git")
            .args(["add", "."])
            .current_dir(&root)
            .status()
            .unwrap();
        std::process::Command::new("git")
            .args(["commit", "-q", "-m", "init"])
            .current_dir(&root)
            .status()
            .unwrap();

        let project_path = project.to_string_lossy().to_string();
        let state: ProjectState = Arc::new(Mutex::new(HashMap::new()));
        let timeout = std::time::Duration::from_secs(30);

        // Run 1: first-ever run, everything unknown, fallback, hashes recorded.
        match handle_run_with_timeout(&project_path, None, state.clone(), timeout).await {
            ClientResponse::RunResult(r) => assert!(
                r.fallback_reason.is_some(),
                "the first-ever run must fall back: {r:?}"
            ),
            ClientResponse::Error { message: e } => {
                panic!("expected a RunResult for run 1, got error: {e}")
            }
        }

        // Run 2: nothing touched. Establishes a settled tree, so run 3's fallback is
        // attributable only to the out-of-project edit.
        match handle_run_with_timeout(&project_path, None, state.clone(), timeout).await {
            ClientResponse::RunResult(r) => {
                assert_eq!(
                    r.selected, 0,
                    "nothing changed, so nothing may be selected: {r:?}"
                );
                assert_eq!(
                    r.fallback_reason, None,
                    "a settled tree must not fall back: {r:?}"
                );
            }
            ClientResponse::Error { message: e } => {
                panic!("expected a RunResult for run 2, got error: {e}")
            }
        }

        // The edit is entirely outside the project directory nitro was pointed at.
        fs::write(root.join("shared").join("lib.py"), "SHARED = 2\n").unwrap();

        match handle_run_with_timeout(&project_path, None, state.clone(), timeout).await {
            ClientResponse::RunResult(r) => {
                let reason = r.fallback_reason.clone().unwrap_or_else(|| {
                    panic!(
                        "an edit elsewhere in the repository has no coverage data and MUST trip the safety \
                         fallback, exactly as the repository-wide git diff used to make it: {r:?}"
                    )
                });
                assert!(
                    reason.contains("shared/lib.py"),
                    "the fallback must name the file that caused it: {reason}"
                );
                assert_eq!(
                    r.passed, 1,
                    "the fallback must actually run the known test: {r:?}"
                );
            }
            ClientResponse::Error { message: e } => {
                panic!("expected a RunResult for run 3, got error: {e}")
            }
        }
    }

    /// A fixture with `files` test files of `per_file` tests each, half of them
    /// deliberately failing, all sharing a helper module -- so the graph records
    /// coverage for a shared file as well as per-file ones, and the merged result
    /// has both passes and failures to get wrong.
    ///
    /// Every test asserts on `shared.step(...)`, whose value the fixture changes
    /// between runs; that is what makes the second run a *selective* run over
    /// every test in the project (they all cover `shared.py`), which is exactly
    /// the shape a pool is meant to handle.
    fn write_wide_fixture_project(dir: &std::path::Path, files: usize, per_file: usize) {
        fs::create_dir_all(dir).unwrap();
        fs::write(dir.join("shared.py"), "def step(n):\n    return n + 1\n").unwrap();
        for file in 0..files {
            let mut src = String::from("from shared import step\n\n");
            for test in 0..per_file {
                // Half the tests fail, deterministically, so pass/fail attribution
                // per test is actually being checked rather than "everything passed".
                let expected = if test % 2 == 0 {
                    "step(1)"
                } else {
                    "step(1) + 1"
                };
                src.push_str(&format!(
                    "def test_m{file}_{test}():\n    assert step(1) == {expected}\n\n"
                ));
            }
            fs::write(dir.join(format!("test_mod{file}.py")), src).unwrap();
        }
        git_init_and_commit(dir);
    }

    fn git_init_and_commit(dir: &std::path::Path) {
        std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(dir)
            .status()
            .unwrap();
        std::process::Command::new("git")
            .args(["config", "user.email", "t@t.com"])
            .current_dir(dir)
            .status()
            .unwrap();
        std::process::Command::new("git")
            .args(["config", "user.name", "t"])
            .current_dir(dir)
            .status()
            .unwrap();
        std::process::Command::new("git")
            .args(["add", "."])
            .current_dir(dir)
            .status()
            .unwrap();
        std::process::Command::new("git")
            .args(["commit", "-q", "-m", "init"])
            .current_dir(dir)
            .status()
            .unwrap();
    }

    /// A comparable view of everything a run is allowed to be judged on: the
    /// client-visible summary plus every pass/fail outcome, ORDER-INSENSITIVELY.
    ///
    /// Sorting is not a convenience here, it is the correct comparison. A pooled
    /// run returns results in partition order and a sequential run in pytest's own
    /// order; the daemon only ever counts them and folds coverage in by ID, so the
    /// property that must hold is "the same set of outcomes", not "the same
    /// sequence".
    fn comparable(
        summary: &RunSummary,
    ) -> (usize, usize, usize, Option<String>, Vec<(String, bool)>) {
        let mut failures: Vec<(String, bool)> = summary
            .failures
            .iter()
            .map(|f| (f.id.clone(), f.passed))
            .collect();
        failures.sort();
        (
            summary.selected,
            summary.passed,
            summary.failed,
            summary.fallback_reason.clone(),
            failures,
        )
    }

    /// Coverage as the graph actually persisted it: every test ID mapped to the
    /// sorted set of files recorded for it, read back off disk through the real
    /// `persist::load`, not from any in-memory copy.
    ///
    /// Read via `impacted_tests` per known file rather than by comparing the two
    /// `graph.json` files as text: `DependencyGraph` is backed by hash maps, so the
    /// serialized key order is not deterministic and two byte-different files can
    /// hold identical data.
    fn persisted_coverage(dir: &std::path::Path) -> Vec<(String, Vec<String>)> {
        let graph = crate::persist::load(dir);
        let mut by_test: HashMap<String, Vec<String>> = HashMap::new();
        let mut files: Vec<String> = graph.known_files().into_iter().collect();
        files.sort();
        for file in files {
            for test_id in graph.impacted_tests(std::slice::from_ref(&file)).test_ids {
                by_test.entry(test_id).or_default().push(file.clone());
            }
        }
        let mut out: Vec<(String, Vec<String>)> = by_test
            .into_iter()
            .map(|(test, mut covered)| {
                covered.sort();
                covered.dedup();
                (test, covered)
            })
            .collect();
        out.sort();
        out
    }

    /// THE LOAD-BEARING PROOF for parallel execution.
    ///
    /// Two byte-identical fixture projects, the same selection driven through each
    /// of them, one on a forced pool and one on the single-worker path -- then
    /// every observable is compared: the client-visible summary, each test's
    /// pass/fail outcome, and the per-test coverage as it landed in the persisted
    /// `.nitro/graph.json`.
    ///
    /// This is the assertion that parallelising execution changed only how fast
    /// the tests ran. Everything a pool could plausibly get wrong shows up here:
    /// a dropped partition (fewer selected), a double-counted one (more selected,
    /// or a duplicate coverage entry), an outcome attributed to the wrong test
    /// (the failures list differs), or coverage merged under the wrong key (the
    /// persisted graph differs). A wrong-partition merge is specifically why the
    /// fixture's tests are a deterministic half-pass/half-fail mix rather than all
    /// green: with all-green results, swapping two tests' outcomes would be
    /// invisible.
    ///
    /// Both halves run the same three-step sequence -- first run falls back and
    /// runs everything (establishing coverage), then `shared.py` changes, then the
    /// selective run under test selects every test in the project.
    #[tokio::test]
    async fn a_pooled_run_produces_exactly_the_same_results_and_coverage_as_the_single_worker_path()
    {
        let files = 6;
        let per_file = 6;
        let expected_total = files * per_file;

        let root = std::env::temp_dir().join(format!(
            "nitrod-server-pool-equivalence-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let pooled_dir = root.join("pooled");
        let single_dir = root.join("single");
        write_wide_fixture_project(&pooled_dir, files, per_file);
        write_wide_fixture_project(&single_dir, files, per_file);

        // 36 tests over 6 files, forced onto 4 workers: above `min_tests_for_pool`
        // and with enough files that partitioning genuinely has to split the batch.
        let pooled_config = PoolConfig {
            max_workers: 4,
            min_tests_for_pool: 12,
            min_tests_per_worker: 6,
        };
        let timeout = std::time::Duration::from_secs(120);

        let mut summaries = Vec::new();
        for (dir, config) in [
            (&pooled_dir, pooled_config),
            (&single_dir, PoolConfig::single()),
        ] {
            let project_path = dir.to_string_lossy().to_string();
            let state: ProjectState = Arc::new(Mutex::new(HashMap::new()));

            // Run 1: nothing is known yet, so this falls back and runs everything,
            // recording coverage for every test. The fallback path is single-worker
            // by construction in both arms (no explicit IDs exist to partition).
            match handle_run_with_config(&project_path, None, state.clone(), timeout, config).await
            {
                ClientResponse::RunResult(r) => {
                    assert!(
                        r.fallback_reason.is_some(),
                        "the first run must fall back: {r:?}"
                    );
                    assert_eq!(
                        r.selected, expected_total,
                        "the fallback run must have run every test: {r:?}"
                    );
                }
                ClientResponse::Error { message: e } => {
                    panic!("expected a RunResult for run 1, got error: {e}")
                }
            }

            // Change the shared module every test depends on, so the selective run
            // below selects all of them.
            fs::write(
                dir.join("shared.py"),
                "def step(n):\n    return n + 1 + 0\n",
            )
            .unwrap();

            match handle_run_with_config(&project_path, None, state.clone(), timeout, config).await
            {
                ClientResponse::RunResult(r) => {
                    assert_eq!(
                        r.fallback_reason, None,
                        "shared.py is a known file, so this must be a selective run: {r:?}"
                    );
                    assert_eq!(
                        r.selected, expected_total,
                        "every test covers shared.py, so all of them must be selected: {r:?}"
                    );
                    summaries.push(r);
                }
                ClientResponse::Error { message: e } => {
                    panic!("expected a RunResult for the selective run, got error: {e}")
                }
            }

            // The pooled arm must genuinely have used several processes, otherwise
            // this whole test would pass by comparing the sequential path to itself.
            let locked = state.lock().await;
            let (pool, _) = locked
                .get(&PathBuf::from(&project_path))
                .expect("the project must still be in state");
            if config.max_workers > 1 {
                assert!(
                    pool.size() > 1,
                    "the pooled arm must actually have grown a pool, got {} worker(s)",
                    pool.size()
                );
            } else {
                assert_eq!(
                    pool.size(),
                    1,
                    "the single-worker arm must never spawn extra workers"
                );
            }
        }

        let pooled = &summaries[0];
        let single = &summaries[1];
        assert_eq!(
            comparable(pooled),
            comparable(single),
            "a pooled run must report exactly what the single-worker run reports -- same selected count, same \
             pass/fail per test, same failure set. pooled={pooled:?} single={single:?}"
        );
        assert_eq!(
            pooled.failed,
            expected_total / 2,
            "sanity: the fixture is half failing, so the comparison has teeth"
        );

        assert_eq!(
            persisted_coverage(&pooled_dir),
            persisted_coverage(&single_dir),
            "the coverage merged from several pool workers must land in the persisted graph exactly as one \
             sequential worker's would -- same tests, same files per test, nothing dropped, duplicated, or \
             attributed to the wrong test"
        );
        assert_eq!(
            persisted_coverage(&pooled_dir).len(),
            expected_total,
            "sanity: every test must have persisted coverage, otherwise the comparison above is vacuous"
        );
    }

    /// The explicit fallback proof required alongside the equivalence test: a
    /// selection too small to be worth splitting must not spawn a pool at all,
    /// even under the production config on a many-core machine. Asserted on the
    /// pool's actual process count, not inferred from timing.
    #[tokio::test]
    async fn a_small_selection_stays_on_the_single_warm_worker() {
        let dir = std::env::temp_dir().join(format!(
            "nitrod-server-small-selection-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        write_wide_fixture_project(&dir, 2, 2); // 4 tests -- below any sane pool floor
        let project_path = dir.to_string_lossy().to_string();

        let state: ProjectState = Arc::new(Mutex::new(HashMap::new()));
        let timeout = std::time::Duration::from_secs(60);
        let config = PoolConfig::from_env();

        match handle_run_with_config(&project_path, None, state.clone(), timeout, config).await {
            ClientResponse::RunResult(r) => {
                assert!(
                    r.fallback_reason.is_some(),
                    "the first run must fall back: {r:?}"
                )
            }
            ClientResponse::Error { message: e } => {
                panic!("expected a RunResult for run 1, got error: {e}")
            }
        }

        fs::write(
            dir.join("shared.py"),
            "def step(n):\n    return n + 1 + 0\n",
        )
        .unwrap();

        match handle_run_with_config(&project_path, None, state.clone(), timeout, config).await {
            ClientResponse::RunResult(r) => {
                assert_eq!(r.fallback_reason, None, "expected a selective run: {r:?}");
                assert_eq!(
                    r.selected, 4,
                    "expected all four tests to be selected: {r:?}"
                );
            }
            ClientResponse::Error { message: e } => {
                panic!("expected a RunResult for the selective run, got error: {e}")
            }
        }

        let locked = state.lock().await;
        let (pool, _) = locked
            .get(&PathBuf::from(&project_path))
            .expect("the project must still be in state");
        assert_eq!(
            pool.size(),
            1,
            "a 4-test selection must not pay for extra interpreters -- pool startup and per-invocation pytest \
             overhead would cost more than the split could save"
        );
    }

    /// Same shape as `write_wide_fixture_project`, but every test burns real CPU
    /// (`burn_iterations` of integer arithmetic) instead of returning instantly,
    /// and all tests pass.
    ///
    /// A benchmark needs work that a second core can actually absorb. Trivial
    /// assertions measure nothing but per-invocation pytest overhead, and
    /// `time.sleep` would measure the OS scheduler rather than parallelism -- it
    /// would show a "speedup" even from threads inside one process. Integer
    /// arithmetic in separate interpreters is the honest version: it is exactly
    /// the work the GIL would serialise inside one process and that separate
    /// processes genuinely run at once.
    fn write_cpu_bound_fixture(
        dir: &std::path::Path,
        files: usize,
        per_file: usize,
        burn_iterations: u64,
    ) {
        fs::create_dir_all(dir).unwrap();
        fs::write(dir.join("shared.py"), "def step(n):\n    return n + 1\n").unwrap();
        for file in 0..files {
            let mut src = String::from("from shared import step\n\n");
            for test in 0..per_file {
                src.push_str(&format!(
                    "def test_m{file}_{test}():\n    total = 0\n    for i in range({burn_iterations}):\n        total += i * i\n    assert step(total) == total + 1\n\n"
                ));
            }
            fs::write(dir.join(format!("test_mod{file}.py")), src).unwrap();
        }
        git_init_and_commit(dir);
    }

    /// Drives one project through a warm-up run plus `timed_runs` selective runs
    /// over its whole test set, returning each selective run's wall clock.
    ///
    /// Run 1 is untimed on purpose: it is the fallback run that establishes the
    /// graph's coverage, and it also leaves the primary worker warm, so the timed
    /// runs compare like with like. The first timed run of a pooled arm still pays
    /// the pool's own spawn + warm-up (that cost is real and is reported), and
    /// later timed runs show the steady state an agent session actually spends its
    /// time in.
    async fn time_selective_runs(
        dir: &std::path::Path,
        config: PoolConfig,
        timed_runs: usize,
    ) -> Vec<Duration> {
        let project_path = dir.to_string_lossy().to_string();
        let state: ProjectState = Arc::new(Mutex::new(HashMap::new()));
        let timeout = Duration::from_secs(600);

        match handle_run_with_config(&project_path, None, state.clone(), timeout, config).await {
            ClientResponse::RunResult(r) => {
                assert!(
                    r.fallback_reason.is_some(),
                    "warm-up run must fall back: {r:?}"
                )
            }
            ClientResponse::Error { message: e } => panic!("warm-up run failed: {e}"),
        }

        let mut timings = Vec::new();
        for run in 0..timed_runs {
            fs::write(
                dir.join("shared.py"),
                format!("def step(n):\n    return n + 1{}\n", " + 0".repeat(run + 1)),
            )
            .unwrap();
            let started = std::time::Instant::now();
            let response =
                handle_run_with_config(&project_path, None, state.clone(), timeout, config).await;
            timings.push(started.elapsed());
            match response {
                ClientResponse::RunResult(r) => {
                    assert_eq!(
                        r.fallback_reason, None,
                        "timed runs must be selective, not fallbacks: {r:?}"
                    );
                    assert_eq!(
                        r.failed, 0,
                        "the benchmark fixture must be all-green: {r:?}"
                    );
                }
                ClientResponse::Error { message: e } => panic!("timed run failed: {e}"),
            }
        }
        timings
    }

    /// The timing evidence for this feature, and the measurement behind the
    /// `MIN_TESTS_FOR_POOL` / `MIN_TESTS_PER_WORKER` thresholds in `crate::pool`.
    ///
    /// Ignored by default: it deliberately burns several seconds of real CPU, which
    /// does not belong in the normal test loop. Run it with
    /// `cargo test -p nitrod -- --ignored --nocapture`.
    ///
    /// Two fixtures, because the honest answer is different for each:
    ///
    /// - 36 CPU-bound tests across 6 files -- the case a pool exists for.
    /// - 12 near-instant tests across 6 files, sitting exactly on the pool floor --
    ///   the case a pool cannot help, where splitting only multiplies pytest's
    ///   per-invocation fixed cost. Measured, printed, and expected to be a small
    ///   loss rather than asserted as a win.
    #[tokio::test]
    #[ignore = "timing benchmark: burns real CPU, run explicitly with --ignored --nocapture"]
    async fn the_pool_is_measurably_faster_on_a_cpu_bound_selection() {
        let root =
            std::env::temp_dir().join(format!("nitrod-server-pool-bench-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);

        let pooled_config = PoolConfig {
            max_workers: 6,
            min_tests_for_pool: 12,
            min_tests_per_worker: 6,
        };
        let single_config = PoolConfig::single();

        // ---- CPU-bound: 36 tests, ~100ms of real arithmetic each ----
        let cpu_single = root.join("cpu-single");
        let cpu_pooled = root.join("cpu-pooled");
        write_cpu_bound_fixture(&cpu_single, 6, 6, 1_500_000);
        write_cpu_bound_fixture(&cpu_pooled, 6, 6, 1_500_000);

        let single_times = time_selective_runs(&cpu_single, single_config, 3).await;
        let pooled_times = time_selective_runs(&cpu_pooled, pooled_config, 3).await;

        println!("\n== 36 CPU-bound tests over 6 files (36 tests selected per run) ==");
        for (run, (s, p)) in single_times.iter().zip(pooled_times.iter()).enumerate() {
            println!(
                "run {}: single-worker {:>7.0}ms   pooled {:>7.0}ms   speedup {:.2}x{}",
                run + 1,
                s.as_secs_f64() * 1000.0,
                p.as_secs_f64() * 1000.0,
                s.as_secs_f64() / p.as_secs_f64(),
                if run == 0 {
                    "   (pooled run also pays pool spawn + warm-up)"
                } else {
                    ""
                }
            );
        }

        // Compare the steady state (runs 2 and 3), which is what an agent session
        // actually spends its time in -- run 1's pooled arm is carrying one-off
        // interpreter startup for the whole pool.
        let steady_single: f64 = single_times[1..].iter().map(|d| d.as_secs_f64()).sum();
        let steady_pooled: f64 = pooled_times[1..].iter().map(|d| d.as_secs_f64()).sum();
        println!(
            "steady-state speedup: {:.2}x\n",
            steady_single / steady_pooled
        );
        assert!(
            steady_pooled < steady_single,
            "the pool must actually be faster on CPU-bound work: single {steady_single:.3}s vs pooled {steady_pooled:.3}s"
        );

        // ---- Trivial: 12 instant tests, exactly at the pool floor ----
        let trivial_single = root.join("trivial-single");
        let trivial_pooled = root.join("trivial-pooled");
        write_cpu_bound_fixture(&trivial_single, 6, 2, 1);
        write_cpu_bound_fixture(&trivial_pooled, 6, 2, 1);

        let trivial_single_times = time_selective_runs(&trivial_single, single_config, 3).await;
        let trivial_pooled_times = time_selective_runs(&trivial_pooled, pooled_config, 3).await;

        println!("== 12 near-instant tests over 6 files (at the pool floor) ==");
        for (run, (s, p)) in trivial_single_times
            .iter()
            .zip(trivial_pooled_times.iter())
            .enumerate()
        {
            println!(
                "run {}: single-worker {:>7.0}ms   pooled {:>7.0}ms   ratio {:.2}x",
                run + 1,
                s.as_secs_f64() * 1000.0,
                p.as_secs_f64() * 1000.0,
                s.as_secs_f64() / p.as_secs_f64()
            );
        }
        println!("(a ratio below 1.00 here is expected, not a bug: with no real per-test work there is nothing for a");
        println!(" second process to absorb, so the extra pytest invocation is pure overhead. It is why the floor exists.)\n");
    }

    #[tokio::test]
    async fn a_dead_worker_is_evicted_from_state_after_a_failed_run() {
        let dir = std::env::temp_dir().join(format!(
            "nitrod-server-dead-worker-test-{}",
            std::process::id()
        ));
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
        let response = handle_run_with_timeout(
            &project_path,
            None,
            state.clone(),
            std::time::Duration::from_secs(10),
        )
        .await;

        match response {
            ClientResponse::Error { message: e } => assert!(
                e.contains("worker run failed"),
                "expected a worker-run-failed error, got: {e}"
            ),
            ClientResponse::RunResult(r) => {
                panic!("expected an Error response, got a RunResult: {r:?}")
            }
        }

        let locked = state.lock().await;
        assert!(
            !locked.contains_key(&PathBuf::from(&project_path)),
            "a dead worker must be evicted from state, not left poisoned for the next request"
        );
    }
}
