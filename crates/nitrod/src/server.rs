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

async fn handle_run(project_path: &str, base_ref: Option<&str>, state: ProjectState) -> ClientResponse {
    let path = PathBuf::from(project_path);

    let files = match changed_files(&path, base_ref) {
        Ok(f) => f,
        Err(e) => return ClientResponse::Error(format!("failed to compute changed files: {e}")),
    };

    let mut state = state.lock().await;
    if !state.contains_key(&path) {
        let worker = match WarmWorker::spawn(&path).await {
            Ok(w) => w,
            Err(e) => return ClientResponse::Error(format!("failed to start worker: {e}")),
        };
        state.insert(path.clone(), (worker, DependencyGraph::new()));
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
    // here, before the timeout arm below needs to mutate `state` again.
    let timeout_result = tokio::time::timeout(WORKER_RUN_TIMEOUT, worker.run_tests(test_ids)).await;

    let worker_response = match timeout_result {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => return ClientResponse::Error(format!("worker run failed: {e}")),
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
            return ClientResponse::Error(format!(
                "worker run timed out after {}s -- the nitro_worker process may be wedged",
                WORKER_RUN_TIMEOUT.as_secs()
            ));
        }
    };

    for result in &worker_response.results {
        if let Some(files) = worker_response.coverage.get(&result.id) {
            graph.record_coverage(&result.id, files);
        }
    }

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
            ClientResponse::Error(e) => panic!("expected RunResult, got error: {e}"),
        }
    }
}
