mod bisect_order;
mod check;
mod ci;
mod daemon;
mod draft_test;
mod graph_seed;
mod impact;
mod init;
mod mcp;
mod verify;
mod workspace;

use clap::{Parser, Subcommand};
use nitro_core::protocol::ClientResponse;
use std::path::PathBuf;

#[derive(Parser)]
#[command(name = "nitro", about = "Beastly fast tests for AI coding agents")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Run tests impacted by the current changes. "Changed" means changed
    /// since nitro LAST REACTED to this tree -- and the daemon's background
    /// pre-runs react too, so a bare run right after an edit can honestly
    /// answer "0 selected" with a note about the background run that already
    /// covered it. For change-vs-git semantics, use --base-ref.
    Run {
        #[arg(short = 'v', long)]
        verbose: bool,
        /// Accepted for pytest-habit compatibility and ignored -- nitro's
        /// default output is already terse.
        #[arg(short = 'q', hide = true)]
        quiet: bool,
        /// Stop at the first failure (passed through to pytest as `-x`).
        /// Combines with normal selection: the impacted tests still run,
        /// just stopped early. Python projects only.
        #[arg(short = 'x')]
        exitfirst: bool,
        /// Emit the complete run result as one JSON object on stdout instead
        /// of the human-oriented summary lines: selection counts, the
        /// fallback reason if any, cache accounting, and every failure with
        /// its full detail. Built for coding agents, which parse structure
        /// reliably and terminal prose unreliably; the exit code still
        /// signals failure the same way, so existing automation keeps
        /// working unchanged.
        #[arg(long)]
        json: bool,
        /// Compute impact against a git ref (`HEAD`, `main`, a SHA) instead
        /// of against nitro's own last reaction to the tree. This is the
        /// stateless, repeatable question: the same uncommitted edit keeps
        /// answering the same way however many times you ask, because git is
        /// the anchor and background runs don't move it.
        #[arg(long)]
        base_ref: Option<String>,
        /// Select and run impacted tests without a background `nitrod` daemon
        /// or its Unix socket: load `.nitro/graph.json` from disk, spawn a
        /// one-shot pool of `nitro_worker` subprocesses (one, or several in
        /// parallel if the selection is large enough to earn it -- see
        /// `nitrod::pool`), run the selected tests, and save the updated
        /// graph back to disk. No process is left running afterwards.
        ///
        /// Intended for CI: a runner is a fresh, one-shot environment with no
        /// long-lived daemon to stay warm across invocations, but it can
        /// still restore `.nitro/graph.json` from a CI cache (e.g. GitHub
        /// Actions' `actions/cache`) before this runs and save it back
        /// after, getting the same impact-analysis test selection the warm
        /// daemon path gives a local session -- just without the
        /// warm-process speed benefit, which doesn't apply to a job that
        /// only runs once anyway. `--base-ref` works exactly as it does
        /// against the daemon, and is the more common CI usage (comparing
        /// against the PR's base branch). See `ci.rs`'s module doc for the
        /// full usage pattern and design rationale.
        #[arg(long)]
        no_daemon: bool,
        /// Run the FULL suite regardless of what changed, and score it into
        /// the trust ledger: a full run whose failures were all already known
        /// increments the project's verified-full-run count -- direct,
        /// accumulating evidence that selective runs haven't hidden a failure.
        /// This is the end-of-task "make sure everything is healthy" run
        /// agents already do, made first-class.
        #[arg(long)]
        all: bool,
        /// Only run tests matching this pytest `-k` expression -- passed
        /// through verbatim. Combines with TARGETS. Python projects only.
        #[arg(short = 'k', value_name = "EXPR")]
        keyword: Option<String>,
        /// Test files, directories, or node IDs to run exactly as given
        /// (e.g. `tests/test_cli.py` or `tests/test_cli.py::test_help`),
        /// bypassing nitro's change-based selection, still on the warm
        /// worker. nitro records what it learns from the run but does NOT
        /// advance its change baseline, so the next plain `nitro run` still
        /// covers everything the targeted run skipped.
        #[arg(value_name = "TARGETS")]
        targets: Vec<String>,
    },
    /// Set this project up for nitro in one idempotent command: install the
    /// Claude Code PreToolUse hook that reroutes pytest/vitest invocations
    /// through `nitro run`, append a `## nitro` section to CLAUDE.md (so
    /// agents learn the commands up front), add `.nitro/` to .gitignore, and
    /// sanity-check the environment (git, plus pytest or node_modules
    /// depending on the detected runtime). There is no pip/npm step and no
    /// config file -- the daemon embeds its own workers.
    Init,
    /// Show which tests the current changes would run, without running
    /// anything: no worker, no pytest, no writes -- the same selection code
    /// `nitro run` uses, answered in milliseconds from `.nitro/graph.json`.
    /// Built for agents planning an edit ("what's the blast radius of
    /// touching this file?") before paying for a real run. Like `nitro run`,
    /// "changed" means changed since nitro LAST REACTED to the tree
    /// (background pre-runs react too) -- "0 file(s) changed" on a real edit
    /// usually means a background run already covered it, and the output
    /// says so. Use --base-ref HEAD for the git-anchored question.
    Impact {
        /// Emit the report as one JSON object (`{"impact": {...}}`) instead
        /// of human-oriented lines.
        #[arg(long)]
        json: bool,
        /// Compute impact against a git ref (`HEAD`, `main`, a SHA) instead
        /// of against nitro's own last reaction to the tree -- stateless and
        /// repeatable: the same uncommitted edit answers the same way every
        /// time, because background runs don't move a git anchor.
        #[arg(long)]
        base_ref: Option<String>,
        /// Pack the would-run tests into N duration-balanced shards for a CI
        /// matrix (LPT over the graph's recorded per-test timings). Each
        /// shard's test list is a ready-made `nitro run <ids>` argument set.
        #[arg(long)]
        shards: Option<usize>,
        /// Turn the test-gap signal into a file: draft a test skeleton for
        /// this uncovered source file -- repo-convention path and naming,
        /// one raising stub per public def. Prints to stdout; add --write
        /// to place it (never overwrites).
        #[arg(long, value_name = "SOURCE_FILE")]
        draft_test: Option<String>,
        /// With --draft-test: write the skeleton at the conventional path
        /// instead of printing it.
        #[arg(long)]
        write: bool,
    },
    /// Run the project's own static checkers -- currently ruff and mypy --
    /// and report one combined verdict. mypy runs through dmypy (its warm
    /// daemon, status file under .nitro/) and answers in ~0.25s where plain
    /// incremental mypy takes seconds; when dmypy cannot honor the project's
    /// config it falls back to plain mypy and says so, never silently
    /// changing which errors the project's own tooling would report. Only
    /// checkers the project has configured itself ([tool.ruff], [tool.mypy],
    /// mypy.ini, ...) ever run.
    Check {
        /// Emit the report as one JSON object (`{"check": {...}}`).
        #[arg(long)]
        json: bool,
    },
    /// The one call that answers "is this edit safe?": run the impacted
    /// tests AND the project's own static checkers (ruff, mypy via dmypy)
    /// concurrently on the warm daemon, and return one verdict. `safe` iff
    /// everything came back clean; exit 1 otherwise. Costs max(tests,
    /// checks), not their sum.
    Verify {
        /// Emit one JSON object (`{"verify": {...}}`).
        #[arg(long)]
        json: bool,
        #[arg(long)]
        base_ref: Option<String>,
    },
    /// Serve nitro as an MCP server over stdio, so any MCP-speaking agent
    /// harness (Codex, Cursor, OpenHands, SDK agents -- not just Claude
    /// Code's hook) gets `nitro_run`/`nitro_impact`/`nitro_check`/
    /// `nitro_status` as first-class tools. Project-scoped: answers for the
    /// directory it is started in. Register e.g.:
    /// `claude mcp add nitro -- nitro mcp`
    Mcp {
        /// Print per-harness registration snippets and exit.
        #[arg(long)]
        help_install: bool,
    },
    /// Stop this project's background daemon (and with it, its warm worker
    /// pool). The daemon also exits on its own after 30 idle minutes
    /// (`NITRO_IDLE` overrides, `NITRO_IDLE=0` keeps it forever); this is the
    /// explicit version for ending a session deliberately. The next
    /// `nitro run` starts a fresh daemon transparently.
    Stop,
    /// Diagnose an order-dependent test: bisect (with PLAIN pytest as ground
    /// truth) which other test this one depends on running first -- or which
    /// one pollutes it. For the trap where a test fails in a selective batch
    /// or alone but passes under the full suite (or the reverse). Python
    /// projects only; costs log2(N) pytest runs.
    BisectOrder {
        /// The failing test's full node id (tests/test_x.py::test_y).
        test_id: String,
    },
    /// Move the dependency graph between machines: CI exports after its full
    /// run, a fresh clone imports, and its first `nitro run` selects like a
    /// machine that has been running all along ("warm from first contact").
    #[command(subcommand)]
    Graph(GraphCommands),
    /// Run the benchmark harness against a fixture repo.
    Bench {
        #[arg(long)]
        repo_dir: PathBuf,
        #[arg(long, default_value_t = 20)]
        invocations: u32,
    },
}

#[derive(Subcommand)]
enum GraphCommands {
    /// Write this project's graph as a portable seed file (with the commit
    /// it describes) for other machines to import.
    Export {
        /// Output path for the seed file.
        #[arg(long, default_value = "nitro-graph-seed.json")]
        out: PathBuf,
    },
    /// Adopt a seed exported elsewhere. Refuses to overwrite existing local
    /// state without --force (local state is the fresher truth). Everything
    /// changed since the seed's commit selects normally on the next run.
    Import {
        /// The seed file to import.
        seed: PathBuf,
        /// Replace existing local graph state.
        #[arg(long)]
        force: bool,
    },
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Commands::Run {
            verbose,
            quiet: _,
            exitfirst,
            json,
            base_ref,
            no_daemon,
            all,
            keyword,
            targets,
        } => {
            let project_path = PathBuf::from(".");
            // An empty-string target (a shell variable that expanded to
            // nothing: `nitro run "$TID"`) would reach pytest as a bare ""
            // argument and silently run the WHOLE suite in targeted mode --
            // observed live. Dropping it degrades to the plain selective
            // run, which is the safe reading of "no target named".
            let targets: Vec<String> = targets
                .into_iter()
                .filter(|t| !t.trim().is_empty())
                .collect();
            let mut extra_args = Vec::new();
            if let Some(expr) = keyword {
                extra_args.push("-k".to_string());
                extra_args.push(expr);
            }
            if all && (!targets.is_empty() || !extra_args.is_empty() || exitfirst) {
                anyhow::bail!("--all runs the whole suite; drop the targets/-k/-x arguments");
            }
            // Workspace root: fan out over member packages instead of
            // treating the root as one project. Only the plain and --all
            // shapes fan out -- targeted runs, -k, -x, --base-ref and
            // --no-daemon are per-package questions, answered by running
            // inside the member.
            if targets.is_empty()
                && extra_args.is_empty()
                && !exitfirst
                && base_ref.is_none()
                && !no_daemon
            {
                if let Some(ws) = workspace::detect(&project_path)? {
                    let failed = workspace::run(&ws, verbose, json, all).await?;
                    if failed {
                        std::process::exit(1);
                    }
                    return Ok(());
                }
            }
            let response = if no_daemon {
                ci::run(
                    &project_path,
                    base_ref.as_deref(),
                    targets,
                    extra_args,
                    all,
                    exitfirst,
                )
                .await?
            } else {
                daemon::run(
                    &project_path,
                    base_ref.as_deref(),
                    verbose,
                    targets,
                    extra_args,
                    all,
                    exitfirst,
                )
                .await?
            };
            if json {
                print_response_json(response);
            } else {
                print_response(response, verbose, exitfirst);
            }
        }
        Commands::Init => {
            init::run(&PathBuf::from("."))?;
        }
        Commands::Impact {
            json,
            base_ref,
            shards,
            draft_test,
            write,
        } => {
            if let Some(source_file) = draft_test {
                draft_test::run(&PathBuf::from("."), &source_file, write)?;
                return Ok(());
            }
            let report = impact::query(&PathBuf::from("."), base_ref.as_deref(), shards)?;
            if json {
                println!("{}", serde_json::json!({ "impact": report }));
            } else {
                impact::print_human(&report, base_ref.is_some());
            }
        }
        Commands::Check { json } => {
            check::check_command(&PathBuf::from("."), json)?;
        }
        Commands::Verify { json, base_ref } => {
            verify::run(&PathBuf::from("."), base_ref.as_deref(), json).await?;
        }
        Commands::Mcp { help_install } => {
            if help_install {
                println!("{}", mcp::INSTALL_HINT);
            } else {
                mcp::serve(&PathBuf::from(".")).await?;
            }
        }
        Commands::Stop => {
            stop_daemon(&PathBuf::from("."));
        }
        Commands::BisectOrder { test_id } => {
            bisect_order::run(&PathBuf::from("."), &test_id)?;
        }
        Commands::Graph(command) => match command {
            GraphCommands::Export { out } => {
                graph_seed::export(&PathBuf::from("."), &out)?;
            }
            GraphCommands::Import { seed, force } => {
                graph_seed::import(&PathBuf::from("."), &seed, force)?;
            }
        },
        Commands::Bench {
            repo_dir,
            invocations,
        } => {
            let status = run_bench(&repo_dir, invocations)?;
            std::process::exit(status.code().unwrap_or(1));
        }
    }
    Ok(())
}

/// Ends this project's daemon via the pid file the daemon writes next to its
/// socket -- SIGTERM, which the daemon's signal arm turns into a full worker
/// reap before exit. Deliberately NOT a socket message: an older daemon that
/// predates any new request variant would reject it and live on, while every
/// daemon that ever wrote a pid file dies to a signal it already handles.
fn stop_daemon(project_path: &std::path::Path) {
    let pid_path = project_path.join(".nitro").join("nitrod.pid");
    let Ok(pid_text) = std::fs::read_to_string(&pid_path) else {
        println!("no daemon is running here (no .nitro/nitrod.pid)");
        return;
    };
    let Ok(pid) = pid_text.trim().parse::<i32>() else {
        eprintln!("nitro: .nitro/nitrod.pid is unreadable; remove it and retry");
        std::process::exit(1);
    };
    // SAFETY: plain libc::kill with a valid signal; no memory is touched.
    let killed = unsafe { libc::kill(pid, libc::SIGTERM) } == 0;
    if killed {
        println!("stopped the daemon (pid {pid}); its worker pool exits with it");
    } else {
        // ESRCH: the daemon already exited (crash, reboot) and left the file.
        println!("no daemon process at pid {pid}; cleaning up stale files");
        let _ = std::fs::remove_file(&pid_path);
        let _ = std::fs::remove_file(project_path.join(".nitro").join("nitrod.sock"));
    }
}

/// Shells out to the benchmark harness. Its "nitro" arm runs `nitro run`
/// as a subprocess (which itself spawns `nitrod`, also resolved via PATH --
/// see daemon.rs's `Command::new("nitrod")`), and both are resolved via
/// PATH lookup, not an absolute path. Verified empirically: neither `nitro`
/// nor `nitrod` is on this machine's ambient PATH (only the `cargo build`
/// output directory has them), so without this, the "nitro" arm would
/// silently fail to find the binary and the whole benchmark would report a
/// meaningless comparison -- not a loud error, since `time_command` in
/// session_simulator.py runs with `check=False`. Fix: prepend the directory
/// containing *this* running binary (i.e. wherever the user's `nitro bench`
/// invocation was actually built to, debug or release, whichever they ran)
/// to the child's PATH, so the nested `nitro run` / `nitrod` calls resolve
/// to the same build without hardcoding a profile.
fn run_bench(
    repo_dir: &std::path::Path,
    invocations: u32,
) -> anyhow::Result<std::process::ExitStatus> {
    let mut cmd = std::process::Command::new("python3");
    cmd.arg(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../bench/speed/session_simulator.py"
    ))
    .arg("--repo-dir")
    .arg(repo_dir)
    .arg("--invocations")
    .arg(invocations.to_string());

    if let Ok(exe) = std::env::current_exe() {
        if let Some(bin_dir) = exe.parent() {
            let existing = std::env::var_os("PATH").unwrap_or_default();
            let mut paths = vec![bin_dir.to_path_buf()];
            paths.extend(std::env::split_paths(&existing));
            if let Ok(new_path) = std::env::join_paths(paths) {
                cmd.env("PATH", new_path);
            }
        }
    }

    Ok(cmd.status()?)
}

/// The agent-facing output: the whole `RunSummary` (or error), serialized
/// exactly as the daemon protocol already defines it, one JSON object on
/// stdout. Nothing is reformatted or summarized on the way through -- an
/// agent gets every failure's full detail in one parse, instead of
/// re-running with --verbose after seeing a bare FAIL line. The exit-code
/// contract is identical to the human path: nonzero on any failure or error.
fn print_response_json(response: ClientResponse) {
    let (payload, failed) = match &response {
        ClientResponse::RunResult(summary) => {
            (serde_json::json!({ "run": summary }), summary.failed > 0)
        }
        ClientResponse::Error { message } => (serde_json::json!({ "error": message }), true),
    };
    println!("{payload}");
    if failed {
        std::process::exit(1);
    }
}

/// "3m 42s" / "42s" / "0.8s" -- the footer's unit of account. Sub-second
/// totals never reach the footer (the print gates require >=10s or a minute
/// crossing), but the function stays total.
fn human_duration(ms: u64) -> String {
    if ms >= 60_000 {
        format!("{}m {}s", ms / 60_000, (ms % 60_000) / 1000)
    } else if ms >= 10_000 {
        format!("{}s", ms / 1000)
    } else {
        format!("{:.1}s", ms as f64 / 1000.0)
    }
}

fn print_response(response: ClientResponse, verbose: bool, exitfirst: bool) {
    if render_response(response, verbose, exitfirst) {
        std::process::exit(1);
    }
}

/// The body of `print_response`, returning "did this run fail" instead of
/// exiting -- workspace mode renders one response per member package and
/// must aggregate verdicts rather than die at the first red package.
fn render_response(response: ClientResponse, verbose: bool, exitfirst: bool) -> bool {
    match response {
        ClientResponse::RunResult(summary) => {
            if let Some(reason) = &summary.fallback_reason {
                println!("nitro: {reason}");
            }
            // De-blended when the cache served anything (blind-session
            // finding: a top line that counts cache replays as bare "passed"
            // reads as overstating what got exercised).
            if summary.cached > 0 {
                println!(
                    "{} selected ({} executed, {} from cache), {} passed, {} failed",
                    summary.selected,
                    summary.selected - summary.cached,
                    summary.cached,
                    summary.passed,
                    summary.failed
                );
            } else {
                println!(
                    "{} selected, {} passed, {} failed",
                    summary.selected, summary.passed, summary.failed
                );
            }
            if summary.speculative {
                println!(
                    "  pre-run in the background when the tree last changed -- \
                     results are for exactly this content"
                );
            }
            // The anti-false-green line: a failure shown on an earlier run
            // that a background run has since observed passing must be
            // ANNOUNCED, never silently dropped from the next summary. States
            // the fact, not the cause -- the agent may have fixed it (and the
            // background run verified the fix), or it may be a failure that
            // only reproduces as a subset (test-order dependence).
            if !summary.background_resolved.is_empty() {
                const RESOLVED_SHOWN: usize = 5;
                let shown: Vec<&str> = summary
                    .background_resolved
                    .iter()
                    .take(RESOLVED_SHOWN)
                    .map(String::as_str)
                    .collect();
                let more = summary.background_resolved.len() - shown.len();
                let suffix = if more > 0 {
                    format!(" (+{more} more)")
                } else {
                    String::new()
                };
                println!(
                    "  RESOLVED: {} previously-reported failure(s) now pass, verified by a \
                     background run: {}{suffix}",
                    summary.background_resolved.len(),
                    shown.join(", ")
                );
                println!(
                    "       if you didn't change code to fix them, they may only fail as a \
                     subset -- `nitro bisect-order <id>` checks test-order dependence"
                );
            }
            // The consumable-delta explainer: a plain run measures change
            // since nitro LAST REACTED to the tree, and background pre-runs
            // react. Without this, "0 selected" right after a real edit
            // reads as the edit being ignored.
            if let Some(note) = &summary.background_note {
                if note.run_all {
                    println!(
                        "  0 selected because nothing changed since nitro's last reaction -- \
                         an idle full-suite verification already ran {} test(s) ({} failed)",
                        note.selected, note.failed
                    );
                } else {
                    let files: Vec<&str> = note
                        .changed_files
                        .iter()
                        .take(3)
                        .map(String::as_str)
                        .collect();
                    let more = note.changed_files.len() - files.len();
                    let suffix = if more > 0 {
                        format!(" (+{more} more)")
                    } else {
                        String::new()
                    };
                    println!(
                        "  0 selected because a background pre-run already reacted to your \
                         last edit{}: {} test(s), {} failed",
                        if files.is_empty() {
                            String::new()
                        } else {
                            format!(" ({}{suffix})", files.join(", "))
                        },
                        note.selected,
                        note.failed
                    );
                }
            }
            // The "why" line the feedback sessions asked for, kept to ONE
            // line: which changed files drove this selection. Only present on
            // selective runs (the daemon leaves it empty everywhere else).
            if !summary.changed_files.is_empty() && summary.selected > 0 {
                let shown: Vec<&str> = summary
                    .changed_files
                    .iter()
                    .take(4)
                    .map(|f| f.as_str())
                    .collect();
                let more = summary.changed_files.len() - shown.len();
                let suffix = if more > 0 {
                    format!(" (+{more} more)")
                } else {
                    String::new()
                };
                println!(
                    "  selected for changes in: {}{suffix} -- `nitro impact` shows the mapping",
                    shown.join(", ")
                );
            }
            // A cached result is still a real answer, but it is not a fresh
            // execution, and a tool that reports results it did not just produce
            // without saying so is one nobody can debug when it's wrong. Always
            // printed (not only under --verbose) when any test was served this way;
            // --verbose additionally names them. Identical on both paths, since
            // `nitro run` and `nitro run --no-daemon` both print through here.
            if verbose && summary.cached > 0 {
                for id in &summary.cached_test_ids {
                    println!("  CACHED {id} (last known result: pass, dependencies byte-identical since)");
                }
            }
            for id in &summary.flaky_test_ids {
                println!(
                    "  FLAKY {id} (failed, then passed alone in a fresh process -- \
                     not caused by your change)"
                );
            }
            if !summary.missing_targets.is_empty() {
                println!(
                    "  {} requested target(s) not found: {}",
                    summary.missing_targets.len(),
                    summary.missing_targets.join(", ")
                );
            }
            if let Some(alarm) = &summary.selection_alarm {
                println!("  SELECTION ALARM: {alarm}");
            }
            if let Some(count) = summary.verified_full_runs {
                println!(
                    "  trust ledger: {count} full run(s) have confirmed selective results \
                     on this project"
                );
            }
            if summary.failed > 0 || verbose {
                // New failures first and in full -- they are the run's actual
                // news. Standing failures are context, not news, and a suite
                // with dozens of them (headless-agent feedback: 61 identical
                // pager failures) buried the one signal line under a page of
                // repetition. Collapse them past a handful; --verbose lists
                // everything.
                let (new_failures, standing): (Vec<_>, Vec<_>) =
                    summary.failures.iter().partition(|f| !f.previously_failing);
                for failure in &new_failures {
                    // A clustered failure is one line by construction: its
                    // detail lives on the representative, and repeating the
                    // attribution lines per member would undo the dedup.
                    if let Some(rep) = &failure.same_failure_as {
                        println!("  FAIL {} (same failure as {rep})", failure.id);
                        continue;
                    }
                    println!("  FAIL {}", failure.id);
                    // Attribution first, detail second: "did I just break this"
                    // is the question the reader answers before reading a
                    // traceback, so it goes where it is read first.
                    if !failure.suspect_changes.is_empty() {
                        println!(
                            "       appeared with your change to: {}",
                            failure.suspect_changes.join(", ")
                        );
                    }
                    if failure.reverting_would_fix {
                        println!(
                            "       reverting this change provably fixes it -- the test \
                             passed on exactly the pre-edit content of all its dependencies"
                        );
                    }
                    if failure.passed_on_this_content {
                        println!(
                            "       nothing changed, and this test has already passed on \
                             exactly this content -- likely test-order dependence; \
                             `nitro bisect-order {}` names what it depends on",
                            failure.id
                        );
                    }
                    if verbose {
                        if let Some(detail) = &failure.failure_detail {
                            println!("{detail}");
                        }
                    }
                }
                const STANDING_SHOWN: usize = 5;
                let shown = if verbose {
                    standing.len()
                } else {
                    STANDING_SHOWN.min(standing.len())
                };
                for failure in &standing[..shown] {
                    println!("  FAIL {} (already failing before this change)", failure.id);
                    if verbose {
                        if let Some(detail) = &failure.failure_detail {
                            println!("{detail}");
                        }
                    }
                }
                if standing.len() > shown {
                    println!(
                        "  ... and {} more already failing before this change \
                         (--verbose lists all)",
                        standing.len() - shown
                    );
                }
            }
            if summary.fallback_reason.is_some() && summary.failed > 0 {
                println!(
                    "  note: failures on a parallel full-suite run can be test-order \
                     dependence in the suite itself -- verify with \
                     NITRO_MAX_WORKERS=1 nitro run --all (the daemon also \
                     re-verifies serially when idle and announces failures that pass)"
                );
            }
            if exitfirst && summary.failed > 0 {
                // -x stops pytest at the first failure: any target past it was
                // never attempted and has NO verdict above. Without this line
                // the summary reads as the whole request's answer -- the
                // review's "silently dropped from every signal" finding.
                println!(
                    "  note: -x stopped at the first failure -- remaining targets were not run"
                );
            }
            // The time-saved footer, rate-limited WITHOUT client-side state:
            // print when this run alone saved >=10s, or when the session
            // total crossed a whole minute during this run -- both computable
            // from the (before, after) pair the two summary fields imply.
            // A line every run would be context noise to an agent; a line at
            // these moments is the feature's receipt.
            if summary.session_runs > 0 {
                let after = summary.session_saved_ms;
                let this_run = summary.session_this_run_saved_ms;
                let before = after - this_run;
                if this_run >= 10_000 || before / 60_000 != after / 60_000 {
                    println!(
                        "  nitro saved ~{} this session ({} run(s), vs recorded full-suite time)",
                        human_duration(after),
                        summary.session_runs
                    );
                }
            }
            summary.failed > 0
        }
        ClientResponse::Error { message } => {
            eprintln!("nitro: {message}");
            true
        }
    }
}
