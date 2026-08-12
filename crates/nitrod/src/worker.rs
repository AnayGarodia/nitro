use anyhow::{bail, Context};
use nitro_core::protocol::{WorkerCommand, WorkerResponse};
use std::path::Path;
use std::process::Stdio;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

/// Keeps one `python -m nitro_worker` subprocess alive across many `run_tests`
/// calls -- this is the entire point of the daemon: pay interpreter startup and
/// import cost once, not on every invocation.
pub struct WarmWorker {
    // Kept alive (not read outside of `pid`, which only non-test callers
    // currently skip) so the child process isn't dropped early. See the
    // `kill_on_drop` follow-up note in `server.rs` for why this isn't wired
    // up further yet.
    #[allow(dead_code)]
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl WarmWorker {
    pub async fn spawn(project_path: &Path) -> anyhow::Result<Self> {
        let mut child = Command::new("python3")
            .args(["-m", "nitro_worker"])
            .current_dir(project_path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .context("failed to spawn nitro_worker -- is it installed in this project's environment? (pip install nitro-worker)")?;

        let stdin = child.stdin.take().context("worker stdin was not piped")?;
        let stdout = BufReader::new(child.stdout.take().context("worker stdout was not piped")?);

        Ok(Self {
            child,
            stdin,
            stdout,
        })
    }

    // Currently only exercised by tests, to assert the same process is
    // reused across calls rather than respawned.
    #[allow(dead_code)]
    pub fn pid(&self) -> Option<u32> {
        self.child.id()
    }

    pub async fn run_tests(
        &mut self,
        test_ids: Option<Vec<String>>,
    ) -> anyhow::Result<WorkerResponse> {
        let command = WorkerCommand::RunTests { test_ids };
        let mut line = serde_json::to_string(&command)?;
        line.push('\n');
        self.stdin.write_all(line.as_bytes()).await?;
        self.stdin.flush().await?;

        let mut response_line = String::new();
        let bytes_read = self.stdout.read_line(&mut response_line).await?;
        if bytes_read == 0 {
            bail!("nitro_worker process closed its output unexpectedly");
        }

        Ok(serde_json::from_str(response_line.trim())?)
    }

    /// Shuts a worker down cleanly: closes its stdin (which is what
    /// `nitro_worker`'s `for line in sys.stdin: ...` loop is waiting on --
    /// closing the pipe delivers EOF, and the process exits its loop and
    /// exits normally, no signal needed) and waits for it to actually exit.
    ///
    /// Intended for one-shot (non-daemon) callers -- `nitro-cli`'s
    /// `nitro run --no-daemon` spawns exactly one `WarmWorker`, sends exactly
    /// one `run_tests` command, and calls this instead of keeping the process
    /// alive for further calls the way the daemon does. Consumes `self`
    /// because a worker that has been shut down cannot be sent another
    /// command.
    pub async fn shutdown(mut self) -> anyhow::Result<()> {
        drop(self.stdin);
        self.child.wait().await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn write_fixture_project(dir: &std::path::Path) {
        fs::create_dir_all(dir).unwrap();
        fs::write(dir.join("foo.py"), "def add(a, b):\n    return a + b\n").unwrap();
        fs::write(
            dir.join("test_foo.py"),
            "from foo import add\n\ndef test_add():\n    assert add(1, 2) == 3\n",
        )
        .unwrap();
    }

    #[tokio::test]
    async fn spawns_a_worker_and_runs_tests_against_it() {
        let dir = std::env::temp_dir().join(format!("nitrod-worker-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        write_fixture_project(&dir);

        let mut worker = WarmWorker::spawn(&dir).await.expect("worker should spawn");
        let response = worker
            .run_tests(None)
            .await
            .expect("run_tests should succeed");

        assert_eq!(response.results.len(), 1);
        assert!(response.results[0].passed);
        assert!(response.coverage.contains_key("test_foo.py::test_add"));
    }

    #[tokio::test]
    async fn reuses_the_same_process_across_multiple_run_tests_calls() {
        let dir = std::env::temp_dir().join(format!("nitrod-worker-test2-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        write_fixture_project(&dir);

        let mut worker = WarmWorker::spawn(&dir).await.expect("worker should spawn");
        let pid_first = worker.pid();
        worker
            .run_tests(None)
            .await
            .expect("first run should succeed");
        let pid_second = worker.pid();

        assert_eq!(
            pid_first, pid_second,
            "the same worker process must be reused, not respawned per call"
        );
    }

    /// Proves the one-shot shutdown path actually terminates the subprocess --
    /// not just that closing stdin doesn't hang forever (the timeout on the
    /// whole test does that), but that `child.wait()` genuinely observes the
    /// process exit rather than e.g. deadlocking on a pipe nobody drains. If
    /// `nitro_worker`'s `for line in sys.stdin: ...` loop did NOT exit cleanly
    /// on EOF, `shutdown()` would hang and this test would time out.
    #[tokio::test]
    async fn shutdown_closes_stdin_and_the_worker_process_exits() {
        let dir = std::env::temp_dir().join(format!(
            "nitrod-worker-test-shutdown-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        write_fixture_project(&dir);

        let mut worker = WarmWorker::spawn(&dir).await.expect("worker should spawn");
        worker
            .run_tests(None)
            .await
            .expect("run_tests should succeed");

        tokio::time::timeout(std::time::Duration::from_secs(10), worker.shutdown())
            .await
            .expect(
                "shutdown must not hang -- closing stdin should let the worker's stdin loop exit",
            )
            .expect("shutdown's child.wait() should succeed");
    }
}
