use anyhow::{bail, Context};
use nitro_core::protocol::{WorkerCommand, WorkerResponse};
use std::path::Path;
use std::process::Stdio;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

/// The whole `nitro_worker` Python package, baked into this binary at compile
/// time and materialized under `.nitro/` before every spawn (content-gated, so
/// steady state is four small reads and no writes). This is what makes nitro
/// zero-config: installing the two Rust binaries is the ENTIRE install -- no
/// `pip install` into every project's environment, no version skew between a
/// daemon and a separately-installed worker (each binary carries exactly the
/// worker it was built with).
///
/// The materialized directory is APPENDED to the child's `PYTHONPATH`, after
/// anything the environment already set. `PYTHONPATH` as a whole still
/// precedes `site-packages` in `sys.path`, so a pip-installed `nitro_worker`
/// is shadowed by the embedded copy -- deliberately: the daemon speaking to
/// the exact worker revision it shipped with beats "whatever happens to be
/// installed" for everyone except a developer editing worker source live, and
/// that developer's checkout path arrives PREPENDED (ahead of the embedded
/// copy) via the `cfg(test)` block in `spawn` below.
///
/// The embedded worker's only hard runtime dependency is pytest (from the
/// target project's own environment). coverage.py became a lazy import on the
/// ctrace fallback path specifically so this copy runs on a stdlib-only
/// interpreter >= 3.12 via `sys.monitoring`.
const EMBEDDED_WORKER_FILES: &[(&str, &str)] = &[
    (
        "nitro_worker/__init__.py",
        include_str!("../../../python/nitro_worker/__init__.py"),
    ),
    (
        "nitro_worker/__main__.py",
        include_str!("../../../python/nitro_worker/__main__.py"),
    ),
    (
        "nitro_worker/_sysmon_tracer.py",
        include_str!("../../../python/nitro_worker/_sysmon_tracer.py"),
    ),
    (
        "nitro_worker/_module_cache.py",
        include_str!("../../../python/nitro_worker/_module_cache.py"),
    ),
    (
        // The JS workers ride in the same directory (see the constant docs
        // below): one materialization, any runtime.
        EMBEDDED_JS_WORKER_PATH,
        include_str!("../../../js/nitro_worker.mjs"),
    ),
    (
        EMBEDDED_JEST_WORKER_PATH,
        include_str!("../../../js/nitro_worker_jest.mjs"),
    ),
    (
        EMBEDDED_GO_WORKER_PATH,
        include_str!("../../../go/nitro_worker.go"),
    ),
];

/// The vitest counterpart of `EMBEDDED_WORKER_FILES`: one self-contained
/// ES module speaking the identical JSON-line protocol, importing vitest from
/// the TARGET project's own node_modules (Node resolution walks up from
/// `.nitro/`, so materializing it inside the project is what makes that work).
const EMBEDDED_JS_WORKER_PATH: &str = "nitro_worker.mjs";
/// The jest counterpart -- same protocol, same in-project materialization,
/// jest resolved from the target's own node_modules via createRequire.
const EMBEDDED_JEST_WORKER_PATH: &str = "nitro_worker_jest.mjs";
/// The Go counterpart -- same protocol, executed with the TARGET project's
/// own toolchain via `go run` (stdlib imports only, so it compiles as an
/// ad-hoc package inside any module). Package-level test ids, `go list
/// -deps` coverage.
const EMBEDDED_GO_WORKER_PATH: &str = "nitro_worker_go.go";

/// Which runtime runs this project's tests. Decided per spawn from on-disk
/// markers -- no config file, consistent with the rest of nitro.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkerKind {
    Python,
    Vitest,
    Jest,
    Go,
}

/// Python markers win outright: nitro's Python support is the mature path,
/// and a repo with both ecosystems (a Python service with a JS frontend)
/// keeps today's behavior rather than silently switching runtimes. `NITRO_LANG`
/// (`python` | `js`) overrides for exactly that mixed-repo case; `js` then
/// still picks between vitest and jest from the project's own markers
/// (vitest first -- it is the mature JS path here, and a repo carrying both
/// keeps the existing behavior).
pub fn detect_worker_kind(project_path: &Path) -> WorkerKind {
    match std::env::var("NITRO_LANG").as_deref().map(str::trim) {
        Ok("js") => return detect_js_kind(project_path).unwrap_or(WorkerKind::Vitest),
        Ok("python") => return WorkerKind::Python,
        Ok("go") => return WorkerKind::Go,
        _ => {}
    }
    let python_markers = [
        "pyproject.toml",
        "pytest.ini",
        "setup.cfg",
        "setup.py",
        "tox.ini",
        "conftest.py",
    ];
    if python_markers.iter().any(|m| project_path.join(m).exists()) {
        return WorkerKind::Python;
    }
    // go.mod beats the JS markers: a Go module with a package.json is a Go
    // service with JS tooling far more often than the reverse, and
    // NITRO_LANG=js covers the exception.
    if project_path.join("go.mod").exists() {
        return WorkerKind::Go;
    }
    detect_js_kind(project_path).unwrap_or(WorkerKind::Python)
}

/// vitest vs jest from on-disk markers; `None` when neither is present.
fn detect_js_kind(project_path: &Path) -> Option<WorkerKind> {
    let vitest_configs = [
        "vitest.config.ts",
        "vitest.config.js",
        "vitest.config.mts",
        "vitest.config.mjs",
        "vitest.config.cts",
        "vitest.config.cjs",
    ];
    if vitest_configs.iter().any(|m| project_path.join(m).exists()) {
        return Some(WorkerKind::Vitest);
    }
    let jest_configs = [
        "jest.config.js",
        "jest.config.ts",
        "jest.config.mjs",
        "jest.config.cjs",
        "jest.config.json",
    ];
    let jest_config_file = jest_configs.iter().any(|m| project_path.join(m).exists());
    // No dedicated config file: both runners are commonly declared only in
    // package.json (vitest inside vite.config.* or bare; jest under a
    // "jest" key or as a dependency). vitest's marker is checked first --
    // see `detect_worker_kind`'s doc for why it wins a tie.
    if let Ok(package_json) = std::fs::read_to_string(project_path.join("package.json")) {
        if package_json.contains("\"vitest\"") {
            return Some(WorkerKind::Vitest);
        }
        if jest_config_file || package_json.contains("\"jest\"") {
            return Some(WorkerKind::Jest);
        }
    } else if jest_config_file {
        return Some(WorkerKind::Jest);
    }
    None
}

/// Writes the embedded worker package under `.nitro/embedded-worker/` and
/// returns that root for `PYTHONPATH`. Every file is compared before it is
/// written, so the common case (already current) touches nothing and the
/// directory self-heals after a binary upgrade or a deleted/mangled file.
/// `None` on any I/O failure: the caller falls back to spawning against the
/// ambient environment exactly as before this existed, and if `nitro_worker`
/// isn't importable there either, the spawn error below says what to do.
fn materialize_embedded_worker(project_path: &Path) -> Option<std::path::PathBuf> {
    let root = project_path.join(".nitro").join("embedded-worker");
    for (relative, content) in EMBEDDED_WORKER_FILES {
        let path = root.join(relative);
        if std::fs::read_to_string(&path).ok().as_deref() == Some(*content) {
            continue;
        }
        std::fs::create_dir_all(path.parent()?).ok()?;
        std::fs::write(&path, content).ok()?;
    }
    Some(root)
}

/// Keeps one `python -m nitro_worker` subprocess alive across many `run_tests`
/// calls -- this is the entire point of the daemon: pay interpreter startup and
/// import cost once, not on every invocation.
/// Which Python runs this project's tests. Bare `python3` off PATH was a
/// real onboarding failure: in a uv-workspace layout (venv at the repo root,
/// package under `packages/*`) the ambient interpreter can't import the
/// project, and the resulting exit-4 was reported with causes that were all
/// wrong. Resolution order, most explicit first:
///
/// 1. `NITRO_PYTHON` -- the escape hatch, used verbatim.
/// 2. `$VIRTUAL_ENV/bin/python` -- an activated venv is the user saying
///    "this one".
/// 3. `<project>/.venv/bin/python`, then `<git toplevel>/.venv/bin/python`
///    -- where `uv`/`python -m venv` conventionally put it; the second is
///    what makes monorepo subdirectories work.
/// 4. `python3` from PATH -- the previous behavior, now the last resort.
pub fn python_interpreter(project_path: &Path) -> std::path::PathBuf {
    if let Ok(explicit) = std::env::var("NITRO_PYTHON") {
        let explicit = explicit.trim();
        if !explicit.is_empty() {
            return std::path::PathBuf::from(explicit);
        }
    }
    if let Ok(venv) = std::env::var("VIRTUAL_ENV") {
        let candidate = Path::new(&venv).join("bin").join("python");
        if candidate.exists() {
            return candidate;
        }
    }
    let mut roots = vec![project_path.to_path_buf()];
    if let Ok(out) = std::process::Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .current_dir(project_path)
        .output()
    {
        if out.status.success() {
            if let Ok(top) = String::from_utf8(out.stdout) {
                let top = std::path::PathBuf::from(top.trim());
                if !roots.contains(&top) {
                    roots.push(top);
                }
            }
        }
    }
    for root in roots {
        let candidate = root.join(".venv").join("bin").join("python");
        if candidate.exists() {
            return candidate;
        }
    }
    std::path::PathBuf::from("python3")
}

pub struct WarmWorker {
    // Held, not read (outside `pid`, which only tests call): dropping the `Child`
    // is what tears the subprocess down, and with `kill_on_drop(true)` set in
    // `spawn` that drop is also what stops an evicted worker from being orphaned.
    #[allow(dead_code)]
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl WarmWorker {
    pub async fn spawn(project_path: &Path) -> anyhow::Result<Self> {
        let kind = detect_worker_kind(project_path);
        let mut command = match kind {
            WorkerKind::Python => {
                let mut c = Command::new(python_interpreter(project_path));
                c.args(["-m", "nitro_worker"]);
                c
            }
            WorkerKind::Vitest | WorkerKind::Jest => {
                // Same materialize-then-run shape as the Python worker, but a
                // single file, and it MUST live inside the project: Node
                // resolves the runner import by walking up from the importing
                // file, so `.nitro/embedded-worker/` finding the project's
                // own node_modules is the entire dependency story.
                let root = materialize_embedded_worker(project_path)
                    .context("could not materialize the embedded JS worker under .nitro/")?;
                let worker_file = match kind {
                    WorkerKind::Jest => EMBEDDED_JEST_WORKER_PATH,
                    _ => EMBEDDED_JS_WORKER_PATH,
                };
                let mut c = Command::new("node");
                c.arg(root.join(worker_file));
                c
            }
            WorkerKind::Go => {
                // The project's own toolchain runs the worker: `go run` of a
                // stdlib-only file compiles it as an ad-hoc package inside
                // any module, and Go's build cache makes the recompile a
                // no-op after the first spawn.
                let root = materialize_embedded_worker(project_path)
                    .context("could not materialize the embedded Go worker under .nitro/")?;
                let mut c = Command::new("go");
                c.arg("run").arg(root.join(EMBEDDED_GO_WORKER_PATH));
                c
            }
        };
        command
            .current_dir(project_path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            // The daemon evicts a worker from its state map on any transport
            // failure or timeout, which drops this struct. Before pooling, that
            // leaked one wedged `python -m nitro_worker` process per eviction
            // (flagged as a known follow-up in `server.rs`'s timeout arm); with a
            // pool the same eviction drops every worker at once, multiplying the
            // leak by the pool size. `kill_on_drop` closes it for both: dropping a
            // `WarmWorker` now kills its process instead of orphaning it. Nothing
            // depends on a dropped worker outliving the drop -- eviction only ever
            // happens when the daemon has already decided that process is
            // unusable, and the graceful path (`shutdown`) waits for the child
            // explicitly rather than relying on the drop.
            .kill_on_drop(true);

        // TEST BUILDS ONLY: run THIS checkout's worker source, not whatever
        // `nitro_worker` happens to be installed.
        //
        // `python3 -m nitro_worker` resolves through the ambient environment, and on a
        // development machine that is an editable install pinned to ONE working copy.
        // Inside a git worktree -- a second working copy of the same repository -- that
        // is somebody else's tree: a change made to `python/nitro_worker` here would
        // appear to have no effect at all, and the daemon's tests would quietly be
        // exercising code that is not in this tree. (Found the hard way: a new field
        // added to the worker's per-test result never showed up in the daemon's tests,
        // because the worker being run was the one in the primary checkout.)
        // Prepending this crate's own `../../python` to the child's PYTHONPATH makes
        // `-m nitro_worker` find this tree's source ahead of site-packages.
        //
        // Set on the child rather than via `std::env::set_var`, which mutates a
        // process-global that other tests are concurrently reading as they spawn their
        // own children. Compiled out entirely of the shipped daemon, which must use
        // whatever worker the project's own environment provides.
        if kind == WorkerKind::Python {
            let mut entries: Vec<std::path::PathBuf> = Vec::new();
            #[cfg(test)]
            entries.push(std::path::PathBuf::from(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../python"
            )));
            if let Some(existing) = std::env::var_os("PYTHONPATH") {
                entries.extend(std::env::split_paths(&existing));
            }
            // LAST, behind everything the environment provides: the copy of the
            // worker this binary was built with (see `EMBEDDED_WORKER_FILES`).
            // Being on PYTHONPATH at all still puts it ahead of site-packages, so
            // this is what runs in a project with no pip-installed worker -- i.e.
            // every project, once installing nitro means installing two binaries
            // and nothing else.
            if let Some(embedded) = materialize_embedded_worker(project_path) {
                entries.push(embedded);
            }
            // `join_paths` rather than a hardcoded `:`, matching what the CLI already
            // does when it prepends to PATH for `nitro bench`, and what the Python-side
            // equivalent does with `os.pathsep`.
            if let Ok(value) = std::env::join_paths(entries) {
                command.env("PYTHONPATH", value);
            }
        }

        let mut child = command.spawn().context(match kind {
            WorkerKind::Python => "failed to spawn nitro_worker (python3 not found on PATH?)",
            WorkerKind::Vitest => "failed to spawn the vitest worker (node not found on PATH?)",
            WorkerKind::Jest => "failed to spawn the jest worker (node not found on PATH?)",
            WorkerKind::Go => "failed to spawn the go worker (go not found on PATH?)",
        })?;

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
        self.run_tests_with_args(test_ids, &[]).await
    }

    /// `run_tests` plus extra runner arguments (a targeted run's `-k`
    /// expression). Kept as a separate method so the many existing callers
    /// stay unchanged and the args-carrying path is easy to find.
    pub async fn run_tests_with_args(
        &mut self,
        test_ids: Option<Vec<String>>,
        extra_args: &[String],
    ) -> anyhow::Result<WorkerResponse> {
        self.send_run_tests_with_args(test_ids, extra_args).await?;
        self.recv_response().await
    }

    /// Write one `run_tests` command and return WITHOUT waiting for the answer.
    ///
    /// Split out of `run_tests` so a pool can hand every one of its workers a
    /// command before reading any reply. That ordering is the whole mechanism by
    /// which pool workers run concurrently: each `send_run_tests` only writes to
    /// its own worker's stdin pipe and returns, so by the time the last command
    /// is written every earlier worker is already executing pytest. Reading the
    /// replies afterwards (one `recv_response` per worker, in order) then costs
    /// roughly the slowest partition, not the sum of all of them.
    ///
    /// `pub(crate)`, not `pub`: send and recv must stay paired one-for-one per
    /// worker, and `crate::pool` is the only thing that pairs them by hand.
    /// (`nitrod` is a library crate as well as a binary now, so a plain `pub`
    /// here would hand this footgun to `nitro-cli` too -- which has no need for
    /// it, since it drives the pool rather than individual workers.) Two sends
    /// without an intervening recv would leave a response queued in the pipe,
    /// and the next recv would return the PREVIOUS command's answer -- results
    /// for a run that isn't the one being reported, which is exactly the
    /// contamination the daemon's eviction logic exists to prevent.
    pub(crate) async fn send_run_tests(
        &mut self,
        test_ids: Option<Vec<String>>,
    ) -> anyhow::Result<()> {
        self.send_run_tests_with_args(test_ids, &[]).await
    }

    pub(crate) async fn send_run_tests_with_args(
        &mut self,
        test_ids: Option<Vec<String>>,
        extra_args: &[String],
    ) -> anyhow::Result<()> {
        self.send(WorkerCommand::RunTests {
            test_ids,
            collect_only: false,
            extra_args: extra_args.to_vec(),
        })
        .await
    }

    /// Ask the worker what a `test_ids: None` run would execute right now, without
    /// executing it -- one live `pytest --collect-only` pass over the whole suite.
    ///
    /// Answered with `WorkerResponse::collected_test_ids`, whose three states
    /// (trustworthy list / untrustworthy / not a probe at all, i.e. a worker
    /// predating this) are interpreted by `crate::pool::classify_probe`. Kept as a
    /// paired send+recv rather than split like `send_run_tests`, because nothing
    /// pipelines a probe: only the primary worker is ever asked, and the pool needs
    /// its answer before it can decide anything else.
    pub(crate) async fn collect_tests(&mut self) -> anyhow::Result<WorkerResponse> {
        self.send(WorkerCommand::RunTests {
            test_ids: None,
            collect_only: true,
            extra_args: vec![],
        })
        .await?;
        self.recv_response().await
    }

    async fn send(&mut self, command: WorkerCommand) -> anyhow::Result<()> {
        let mut line = serde_json::to_string(&command)?;
        line.push('\n');
        self.stdin.write_all(line.as_bytes()).await?;
        self.stdin.flush().await?;
        Ok(())
    }

    /// Read exactly one response line written in reply to a previous
    /// `send_run_tests`.
    pub(crate) async fn recv_response(&mut self) -> anyhow::Result<WorkerResponse> {
        let mut response_line = String::new();
        let bytes_read = self.stdout.read_line(&mut response_line).await?;
        if bytes_read == 0 {
            bail!("nitro_worker process closed its output unexpectedly");
        }

        // A parse failure here is almost always ONE thing: the `nitro_worker`
        // installed in the project's environment is a different version from this
        // daemon. The daemon spawns `python3 -m nitro_worker` out of the target
        // repo's own interpreter (that is the whole point -- the worker has to
        // import the project's code), so nothing guarantees the two ship together
        // on a machine where the package was installed separately, or editable
        // from another checkout.
        //
        // serde's own message for that is `invalid type: sequence, expected a map
        // at line 1 column 315996`, which tells a user nothing and points at a
        // column of a JSON blob they will never see. Naming the likely cause and
        // the fix costs one line and turns a mystery into an action. The raw error
        // is kept, because the other possible cause -- a worker that printed
        // something onto the protocol stream -- shows up in it.
        serde_json::from_str(response_line.trim()).map_err(|e| {
            anyhow::anyhow!(
                "could not parse the worker's response ({e}). This usually means the \
                 `nitro_worker` installed in this project's Python environment is a \
                 different version from nitrod -- reinstall it (`pip install -e \
                 <nitro>/python`) so the two match."
            )
        })
    }

    /// Shuts a worker down cleanly: closes its stdin (which is what
    /// `nitro_worker`'s `for line in sys.stdin: ...` loop is waiting on --
    /// closing the pipe delivers EOF, and the process exits its loop and
    /// exits normally, no signal needed) and waits for it to actually exit.
    ///
    /// Intended for one-shot (non-daemon) callers -- `nitro-cli`'s
    /// `nitro run --no-daemon` runs exactly one batch and then calls
    /// `WorkerPool::shutdown`, which calls this for every worker it holds,
    /// instead of keeping the processes alive for further calls the way the
    /// daemon does. Consumes `self` because a worker that has been shut down
    /// cannot be sent another command.
    ///
    /// Only for a worker known to be healthy and idle. A wedged worker may
    /// never reach EOF on its stdin loop, so `child.wait()` here would hang;
    /// callers in that situation drop the worker instead, which kills it via
    /// `kill_on_drop`.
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

    /// Runtime detection across the three workers, pinned: python markers
    /// beat everything; vitest beats jest on a tie (the mature JS path keeps
    /// its projects); jest is picked from a config file or a package.json
    /// mention; no markers at all stays python (today's default).
    #[test]
    fn worker_kind_detection_orders_python_then_vitest_then_jest() {
        use std::sync::atomic::{AtomicU32, Ordering};
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let fresh = || {
            let dir = std::env::temp_dir().join(format!(
                "nitrod-detect-test-{}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            dir
        };

        let dir = fresh();
        fs::write(dir.join("package.json"), r#"{"jest": {}}"#).unwrap();
        assert_eq!(detect_worker_kind(&dir), WorkerKind::Jest);

        let dir = fresh();
        fs::write(dir.join("jest.config.js"), "module.exports = {};").unwrap();
        fs::write(dir.join("package.json"), r#"{"name": "x"}"#).unwrap();
        assert_eq!(detect_worker_kind(&dir), WorkerKind::Jest);

        // jest config file, no package.json at all (workspace subdir).
        let dir = fresh();
        fs::write(dir.join("jest.config.js"), "module.exports = {};").unwrap();
        assert_eq!(detect_worker_kind(&dir), WorkerKind::Jest);

        // Tie: a repo mentioning both runners keeps vitest.
        let dir = fresh();
        fs::write(
            dir.join("package.json"),
            r#"{"devDependencies": {"vitest": "^4", "jest": "^30"}}"#,
        )
        .unwrap();
        assert_eq!(detect_worker_kind(&dir), WorkerKind::Vitest);

        // Python markers beat any JS marker.
        let dir = fresh();
        fs::write(dir.join("package.json"), r#"{"jest": {}}"#).unwrap();
        fs::write(dir.join("pyproject.toml"), "[project]\nname='x'\n").unwrap();
        assert_eq!(detect_worker_kind(&dir), WorkerKind::Python);

        // go.mod alone is a Go module...
        let dir = fresh();
        fs::write(dir.join("go.mod"), "module example.com/x\n").unwrap();
        assert_eq!(detect_worker_kind(&dir), WorkerKind::Go);

        // ...and beats JS markers (a Go service with JS tooling), but loses
        // to Python markers (the mature path keeps winning).
        let dir = fresh();
        fs::write(dir.join("go.mod"), "module example.com/x\n").unwrap();
        fs::write(dir.join("package.json"), r#"{"jest": {}}"#).unwrap();
        assert_eq!(detect_worker_kind(&dir), WorkerKind::Go);
        fs::write(dir.join("pyproject.toml"), "[project]\nname='x'\n").unwrap();
        assert_eq!(detect_worker_kind(&dir), WorkerKind::Python);

        // Nothing at all: python, today's default.
        let dir = fresh();
        assert_eq!(detect_worker_kind(&dir), WorkerKind::Python);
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

    /// A worker whose protocol shape predates the per-test LINE NUMBERS in
    /// `coverage` must fail LOUDLY and legibly, not silently or cryptically.
    ///
    /// This is a real deployment shape, not a hypothetical: the daemon spawns
    /// `python3 -m nitro_worker` out of the TARGET project's interpreter, so the
    /// worker is whatever that environment has installed -- which on a machine
    /// with an editable install pointed at another checkout is a different
    /// version of this file's counterpart. Hit exactly that way while verifying
    /// this change.
    ///
    /// serde's own message ("invalid type: sequence, expected a map at line 1
    /// column 315996") names a column of a JSON blob the user will never see. The
    /// assertion here is on the ACTIONABLE part, since that is the part with any
    /// value.
    ///
    /// The stand-in worker is planted in the project directory itself, which is
    /// the worker's CWD: `python -m` puts the CWD at the front of `sys.path`,
    /// ahead of the PYTHONPATH entry these tests use to pin the real worker.
    #[tokio::test]
    async fn a_worker_speaking_the_old_coverage_shape_fails_with_an_actionable_error() {
        let dir =
            std::env::temp_dir().join(format!("nitrod-worker-test-skew-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        write_fixture_project(&dir);
        fs::create_dir_all(dir.join("nitro_worker")).unwrap();
        fs::write(dir.join("nitro_worker/__init__.py"), "").unwrap();
        fs::write(
            dir.join("nitro_worker/__main__.py"),
            "import json, sys\n\
             for line in sys.stdin:\n\
             \x20   if not line.strip():\n\
             \x20       continue\n\
             \x20   sys.stdout.write(json.dumps({\n\
             \x20       \"results\": [{\"id\": \"test_foo.py::test_add\", \"passed\": True,\n\
             \x20                     \"duration_ms\": 1, \"failure_detail\": None}],\n\
             \x20       \"coverage\": {\"test_foo.py::test_add\": [\"foo.py\"]},\n\
             \x20       \"error\": None, \"missing_test_ids\": []}) + \"\\n\")\n\
             \x20   sys.stdout.flush()\n",
        )
        .unwrap();

        let mut worker = WarmWorker::spawn(&dir).await.expect("worker should spawn");
        let err = worker
            .run_tests(None)
            .await
            .expect_err("an old-shape coverage map must not parse")
            .to_string();

        assert!(
            err.contains("nitro_worker") && err.contains("different version"),
            "the error must name the likely cause and the fix, got: {err}"
        );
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

    /// THE ZERO-CONFIG CLAIM, tested at its weakest link: the worker package
    /// this binary embeds must be complete and importable with NOTHING from
    /// the ambient Python environment. `-S` disables site-packages, so the
    /// editable dev install that normally provides `nitro_worker` on this
    /// machine cannot rescue a missing or broken embedded file -- only the
    /// materialized directory on PYTHONPATH can satisfy the import.
    /// (`__main__.py` needs pytest, which `-S` also hides, so it is
    /// syntax-checked via py_compile rather than imported.)
    #[tokio::test]
    async fn the_embedded_worker_is_complete_without_any_pip_install() {
        let dir = std::env::temp_dir().join(format!(
            "nitrod-embedded-worker-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let root = materialize_embedded_worker(&dir).expect("materialization must succeed");
        assert!(root.starts_with(dir.join(".nitro")));

        let import_check = std::process::Command::new("python3")
            .args([
                "-S",
                "-c",
                "import nitro_worker, nitro_worker._sysmon_tracer, nitro_worker._module_cache",
            ])
            .env("PYTHONPATH", &root)
            .output()
            .expect("python3 should run");
        assert!(
            import_check.status.success(),
            "embedded package must import with site-packages disabled: {}",
            String::from_utf8_lossy(&import_check.stderr)
        );

        let main_path = root.join("nitro_worker/__main__.py");
        let compile_check = std::process::Command::new("python3")
            .args(["-S", "-m", "py_compile", &main_path.to_string_lossy()])
            .output()
            .expect("python3 should run");
        assert!(
            compile_check.status.success(),
            "embedded __main__.py must be valid source: {}",
            String::from_utf8_lossy(&compile_check.stderr)
        );

        // Re-materializing over current content must rewrite nothing (the
        // steady-state no-write path), and a deleted file must self-heal.
        let before = std::fs::metadata(&main_path).unwrap().modified().unwrap();
        materialize_embedded_worker(&dir).unwrap();
        assert_eq!(
            before,
            std::fs::metadata(&main_path).unwrap().modified().unwrap(),
            "an already-current file must not be rewritten"
        );
        std::fs::remove_file(&main_path).unwrap();
        materialize_embedded_worker(&dir).unwrap();
        assert!(main_path.exists(), "a deleted file must be restored");
    }

    #[test]
    fn worker_kind_detection_prefers_python_and_needs_positive_vitest_evidence() {
        let dir =
            std::env::temp_dir().join(format!("nitrod-worker-kind-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // Nothing at all: Python, the mature default.
        assert_eq!(detect_worker_kind(&dir), WorkerKind::Python);

        // A vitest dependency in package.json is positive evidence.
        std::fs::write(
            dir.join("package.json"),
            r#"{"devDependencies": {"vitest": "^4.0.0"}}"#,
        )
        .unwrap();
        assert_eq!(detect_worker_kind(&dir), WorkerKind::Vitest);

        // A dedicated vitest config is too, package.json or not.
        std::fs::write(dir.join("vitest.config.ts"), "export default {}").unwrap();
        assert_eq!(detect_worker_kind(&dir), WorkerKind::Vitest);

        // Any Python marker wins over both: a mixed repo keeps today's
        // behavior instead of silently switching runtimes.
        std::fs::write(dir.join("pyproject.toml"), "[tool.pytest.ini_options]").unwrap();
        assert_eq!(detect_worker_kind(&dir), WorkerKind::Python);
    }
}
