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
/// had) and grows on demand, only for runs large enough to earn the extra
/// processes. See `crate::pool` for the sizing rules, and for how a fallback
/// "run everything" run gets a list of IDs to spread over them without giving up
/// the completeness of letting pytest discover the suite itself.
type ProjectState = Arc<Mutex<HashMap<PathBuf, (WorkerPool, DependencyGraph)>>>;
/// The same shared state, visible to `crate::watch`'s speculative runs so a
/// pre-run executes against exactly the pool and graph a real request would.
pub type SharedProjectState = ProjectState;

/// Ceiling on a single worker round trip. The worker's own `read_line` has no
/// timeout of its own (see Task 6), so a wedged Python subprocess would
/// otherwise hang a client's `Run` request forever with no way to know
/// anything went wrong. This bounds that at the server boundary instead.
///
/// `pub` so `nitro-cli`'s one-shot CI path (`nitro run --no-daemon`) applies
/// the same ceiling to its own worker call instead of picking its own number.
pub const DEFAULT_WORKER_RUN_TIMEOUT: Duration = Duration::from_secs(900);

/// The run-call ceiling, resolved per invocation: `NITRO_TIMEOUT` (seconds)
/// overrides, otherwise 15 minutes. The old hardcoded 120s was a REAL user
/// blocker, and backwards: this timeout exists to detect a wedged worker,
/// but any suite slower than the constant could never even establish its
/// baseline -- and slow suites are exactly where impact analysis matters
/// most (a 279s suite timed out twice and could not onboard at all, with
/// pool width unable to help because the ceiling bounds the whole batch).
/// A wedge now costs at most 15 idle minutes before eviction, which is
/// cheap next to locking those suites out entirely.
pub fn worker_run_timeout() -> Duration {
    std::env::var("NITRO_TIMEOUT")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&secs| secs > 0)
        .map(Duration::from_secs)
        .unwrap_or(DEFAULT_WORKER_RUN_TIMEOUT)
}

/// How long the daemon may sit with no client activity and no in-flight work
/// before it exits on its own. The dogfood finding this answers: an
/// uninstructed agent's sharpest criticism was the daemon plus its whole
/// worker pool lingering forever after the session ended. A warm daemon is
/// only worth its memory while someone is iterating; half an hour of silence
/// means the session moved on, and the next `nitro run` transparently starts
/// a fresh daemon anyway (that path has existed since day one), so the only
/// cost of exiting is the next invocation being a cold one. `NITRO_IDLE=0`
/// disables; any other value overrides in seconds.
const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(30 * 60);

fn idle_timeout() -> Option<Duration> {
    match std::env::var("NITRO_IDLE").as_deref().map(str::trim) {
        Ok("0") => None,
        Ok(value) => value
            .parse::<u64>()
            .ok()
            .map(Duration::from_secs)
            .or(Some(DEFAULT_IDLE_TIMEOUT)),
        Err(_) => Some(DEFAULT_IDLE_TIMEOUT),
    }
}

/// How long the daemon must sit quiet before it spends the idle CPU on a
/// full-suite verification run -- the trust ledger filling itself. The
/// ledger only grows on `--all` runs, agents rarely volunteer those, and
/// "can I trust the selection" was the recurring dogfood question; this
/// answers it with idle time nobody was using. `NITRO_IDLE_VERIFY=off`
/// disables, `NITRO_IDLE_VERIFY=<seconds>` overrides, `always` keeps the
/// default delay but lifts the suite-size cap (see `idle_verify_candidate`).
const DEFAULT_IDLE_VERIFY_AFTER: Duration = Duration::from_secs(120);

fn idle_verify_after() -> Option<Duration> {
    match std::env::var("NITRO_IDLE_VERIFY").as_deref().map(str::trim) {
        Ok("off") | Ok("0") => None,
        Ok("always") => Some(DEFAULT_IDLE_VERIFY_AFTER),
        Ok(value) => value
            .parse::<u64>()
            .ok()
            .map(Duration::from_secs)
            .or(Some(DEFAULT_IDLE_VERIFY_AFTER)),
        Err(_) => Some(DEFAULT_IDLE_VERIFY_AFTER),
    }
}

/// Which project (if any) gets this idle period's verification. Eligible:
/// baseline established (a first-contact project has nothing to verify
/// against) and not yet verified this quiet period. The suite-size cap is
/// the UX hinge: a verification HOLDS THE PROJECT LOCK, so a returning
/// agent's first request waits behind it -- bounded by suite duration. A
/// recorded full-suite estimate under 60s makes that worst case a bounded
/// blip; anything larger only verifies under NITRO_IDLE_VERIFY=always. No
/// recorded durations means no estimate, which reads as "too big" -- the
/// safe direction for the lock, and one real `--all` fixes it.
async fn idle_verify_candidate(
    state: &ProjectState,
    already_verified: &std::collections::HashSet<PathBuf>,
) -> Option<PathBuf> {
    const IDLE_VERIFY_MAX_SUITE_MS: u64 = 60_000;
    let lift_cap = std::env::var("NITRO_IDLE_VERIFY").as_deref() == Ok("always");
    let mut state = state.lock().await;
    for (project, (_, graph)) in state.iter_mut() {
        if already_verified.contains(project) || !graph.baseline_established() {
            continue;
        }
        let estimate: Option<u64> = full_suite_estimate_ms(graph);
        let small_enough = matches!(estimate, Some(ms) if ms < IDLE_VERIFY_MAX_SUITE_MS);
        if small_enough || lift_cap {
            return Some(project.clone());
        }
    }
    None
}

/// One full-suite run through the production `--all` path: same scoring,
/// same trust-ledger increment, same SELECTION ALARM check a user-invoked
/// `nitro run --all` gets. The result is discarded as display (nobody is
/// watching) -- its entire effect is the graph: verified_full_runs grows,
/// standing failures refresh, and the next request's summary line carries
/// the higher count. Failures here are logged, never raised: a broken idle
/// verification must not take the daemon down.
///
/// Single worker, deliberately: this run is the trust anchor, so it must
/// reproduce what plain `pytest` says, not what nitro's own partitioning
/// says. A suite with hidden test-order dependence (click: 57-61 pager
/// tests that need imports earlier tests perform) fails under a parallel
/// split and passes serially -- verifying in parallel would re-manufacture
/// exactly the failures this run exists to adjudicate, while the serial
/// result lets the next request announce them RESOLVED with the
/// bisect-order hint. Nobody is watching an idle run, so serial costs
/// nothing anyone feels; the suite-size cap in `idle_verify_candidate`
/// already bounds the lock hold.
async fn run_idle_verification(project: &Path, state: ProjectState) {
    let options = RunOptions {
        targets: Vec::new(),
        extra_args: Vec::new(),
        run_all: true,
        exit_first: false,
    };
    let project_str = project.to_string_lossy().to_string();
    let response = handle_run_with_options(
        &project_str,
        None,
        options,
        state.clone(),
        worker_run_timeout(),
        PoolConfig::single(),
    )
    .await;
    match response {
        ClientResponse::RunResult(summary) => {
            record_background_run_note(project, &state, &summary, true).await;
            eprintln!(
                "nitrod: idle verification for {} -- {} tests, {} failed{}",
                project.display(),
                summary.selected,
                summary.failed,
                summary
                    .verified_full_runs
                    .map(|n| format!(", trust ledger now {n}"))
                    .unwrap_or_default()
            );
        }
        ClientResponse::Error { message } => {
            eprintln!(
                "nitrod: idle verification for {} failed: {message}",
                project.display()
            );
        }
    }
}

pub async fn serve(socket_path: &Path) -> Result<()> {
    let _ = std::fs::remove_file(socket_path);
    if let Some(parent) = socket_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let listener = UnixListener::bind(socket_path)?;
    // The pid file is what lets `nitro stop` end this daemon cleanly (SIGTERM
    // -> the select arm below -> workers reaped) without any protocol change
    // an older daemon could not parse.
    let pid_path = socket_path.with_file_name("nitrod.pid");
    let _ = std::fs::write(&pid_path, std::process::id().to_string());
    let state: ProjectState = Arc::new(Mutex::new(HashMap::new()));
    let speculation = crate::watch::Speculation::default();
    // Idle accounting: a connection marks activity when it ARRIVES and when
    // its handler FINISHES, and the in-flight count gates the idle exit --
    // otherwise a single long run (accepted long ago, still executing) would
    // read as silence and the daemon would exit mid-run.
    let last_activity = Arc::new(std::sync::Mutex::new(std::time::Instant::now()));
    let in_flight = Arc::new(std::sync::atomic::AtomicUsize::new(0));

    // A SIGTERM/SIGINT must reap every warm worker before this process dies.
    // The workers are `kill_on_drop(true)` children, but a signal's default
    // disposition kills the daemon WITHOUT running destructors -- which is
    // exactly how idle `python -m nitro_worker` orphans were observed
    // accumulating across daemon restarts (a worker blocked mid-run never
    // reads its closed stdin, so the EOF that normally ends it never gets
    // looked at). Handling the signal and clearing the state map drops every
    // pool, which kills every child, before exiting. SIGKILL remains
    // unhandleable by definition; the stdin-EOF exit covers idle workers for
    // that case.
    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let mut sigint = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;

    // One idle verification per quiet period, per project: reset by any
    // client activity, so an agent that comes back and edits gets a fresh
    // one after the next quiet stretch. `exhausted` parks the verify arm
    // once every known project has had its turn -- without it the arm would
    // re-fire instantly forever (elapsed stays past the threshold) and spin
    // the select loop.
    let mut idle_verified: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();
    let mut idle_verify_exhausted = false;
    loop {
        // Recomputed every iteration from the last activity mark, so any
        // accept or handler completion pushes the horizon out.
        let idle_check = async {
            match idle_timeout() {
                Some(timeout) => {
                    let elapsed = last_activity
                        .lock()
                        .map(|t| t.elapsed())
                        .unwrap_or_default();
                    tokio::time::sleep(timeout.saturating_sub(elapsed)).await;
                }
                None => std::future::pending::<()>().await,
            }
        };
        let idle_verify_check = async {
            match idle_verify_after() {
                Some(after) if !idle_verify_exhausted => {
                    let elapsed = last_activity
                        .lock()
                        .map(|t| t.elapsed())
                        .unwrap_or_default();
                    tokio::time::sleep(after.saturating_sub(elapsed)).await;
                }
                _ => std::future::pending::<()>().await,
            }
        };
        tokio::select! {
            accepted = listener.accept() => {
                let (stream, _) = accepted?;
                if let Ok(mut t) = last_activity.lock() {
                    *t = std::time::Instant::now();
                }
                // Client activity opens the next quiet period: every project
                // earns a fresh idle verification after this session's edits.
                idle_verified.clear();
                idle_verify_exhausted = false;
                in_flight.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let state = state.clone();
                let speculation = speculation.clone();
                let last_activity = last_activity.clone();
                let in_flight = in_flight.clone();
                tokio::spawn(async move {
                    if let Err(e) = handle_client(stream, state, speculation).await {
                        eprintln!("nitrod: client handler error: {e}");
                    }
                    if let Ok(mut t) = last_activity.lock() {
                        *t = std::time::Instant::now();
                    }
                    in_flight.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
                });
            }
            _ = idle_verify_check => {
                let quiet = in_flight.load(std::sync::atomic::Ordering::SeqCst) == 0
                    && last_activity
                        .lock()
                        .map(|t| idle_verify_after().is_some_and(|after| t.elapsed() >= after))
                        .unwrap_or(false);
                if quiet {
                    match idle_verify_candidate(&state, &idle_verified).await {
                        Some(project) => {
                            idle_verified.insert(project.clone());
                            run_idle_verification(&project, state.clone()).await;
                        }
                        None => idle_verify_exhausted = true,
                    }
                }
                // Not quiet, or nothing eligible: loop and re-arm.
            }
            _ = idle_check => {
                let quiet = in_flight.load(std::sync::atomic::Ordering::SeqCst) == 0
                    && last_activity
                        .lock()
                        .map(|t| idle_timeout().is_some_and(|timeout| t.elapsed() >= timeout))
                        .unwrap_or(false);
                if quiet {
                    break;
                }
                // A request is mid-flight (or activity just happened): loop
                // around and re-arm the timer against the fresh mark.
            }
            _ = sigterm.recv() => break,
            _ = sigint.recv() => break,
        }
    }
    state.lock().await.clear();
    // Leave nothing behind that could make a later `nitro run` talk to a
    // socket no one is listening on, or `nitro stop` signal a reused pid.
    let _ = std::fs::remove_file(socket_path);
    let _ = std::fs::remove_file(&pid_path);
    Ok(())
}

async fn handle_client(
    stream: UnixStream,
    state: ProjectState,
    speculation: crate::watch::Speculation,
) -> Result<()> {
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);
    let mut line = String::new();
    reader.read_line(&mut line).await?;

    let request: ClientRequest = serde_json::from_str(line.trim())?;
    let response = match request {
        ClientRequest::Run {
            project_path,
            base_ref,
            targets,
            extra_args,
            run_all,
            exit_first,
            ..
        } => {
            let options = RunOptions {
                targets,
                extra_args,
                run_all,
                exit_first,
            };
            handle_run(
                &project_path,
                base_ref.as_deref(),
                options,
                state,
                speculation,
            )
            .await
        }
    };

    let mut out = serde_json::to_string(&response)?;
    out.push('\n');
    write_half.write_all(out.as_bytes()).await?;
    Ok(())
}

/// How a `nitro run` departs from the default "select from the diff" mode --
/// straight off the wire from `ClientRequest::Run`'s optional fields. All
/// three carry the agent-behavior study's two build items: target passthrough
/// (`targets` + `extra_args`) and the verified full run (`run_all`).
#[derive(Debug, Clone, Default)]
pub(crate) struct RunOptions {
    /// Paths / node IDs the agent named on the command line, run exactly as
    /// given (selection bypassed). Empty = no explicit targets.
    pub targets: Vec<String>,
    /// Extra runner arguments (today: `-k EXPR` and `-x`), appended to the invocation.
    pub extra_args: Vec<String>,
    /// `nitro run --all`: force a full-suite run and score it into the trust
    /// ledger (see `DependencyGraph::verified_full_runs`).
    pub run_all: bool,
    /// pytest's `-x`, as an execution modifier on whatever would otherwise
    /// run: selection still happens, the dispatch appends `-x`, and the
    /// baseline advances only if nothing failed (an early stop means later
    /// selected tests never ran). See `ClientRequest::Run::exit_first`.
    pub exit_first: bool,
}

impl RunOptions {
    /// A plain diff-selected run -- the only shape speculation may claim,
    /// since a speculative pre-run always ran exactly this shape.
    fn is_plain(&self) -> bool {
        self.targets.is_empty() && self.extra_args.is_empty() && !self.run_all && !self.exit_first
    }

    /// Targeted mode: run the agent's chosen subset instead of selecting.
    /// Mutually exclusive with `run_all` by construction at the CLI, but if
    /// both ever arrive, `run_all` wins -- running MORE, never fewer.
    fn is_targeted(&self) -> bool {
        !self.run_all && !(self.targets.is_empty() && self.extra_args.is_empty())
    }
}

/// Production entry point -- always uses the real `worker_run_timeout()`.
/// Delegates to `handle_run_with_options`, which takes the timeout as a
/// parameter so tests can override it with something far shorter than 120s
/// to exercise the timeout-eviction path without actually waiting 120s.
async fn handle_run(
    project_path: &str,
    base_ref: Option<&str>,
    options: RunOptions,
    state: ProjectState,
    speculation: crate::watch::Speculation,
) -> ClientResponse {
    let request_started = std::time::Instant::now();
    let project = PathBuf::from(project_path);
    // Arm the watcher on first contact, so every LATER edit gets a
    // speculative pre-run. This request itself may already be servable from
    // one: claim on an exact whole-tree fingerprint match (see crate::watch's
    // module doc -- a wrong serve is structurally impossible, a miss is just
    // today's behavior). base_ref requests ask a different question (diff
    // against a ref, not against nitro's own last run) and never claim.
    speculation.ensure_watching(&project, state.clone()).await;
    if base_ref.is_none() && options.is_plain() {
        if let Ok(scan) = run::scan_changes(&project, None) {
            if let Some(hashes) = scan.scanned_hashes() {
                let fp = crate::watch::fingerprint(hashes);
                if let Some(mut response) =
                    speculation.claim(&project, &fp, worker_run_timeout()).await
                {
                    // Label it -- see `RunSummary::speculative`. The one
                    // place a claimed response leaves the daemon.
                    if let ClientResponse::RunResult(summary) = &mut response {
                        summary.speculative = true;
                    }
                    // Re-arm: the claim emptied the slot, and the agent's
                    // likeliest next ask is a confirming re-run on this very
                    // tree. Fire-and-forget; a wrong guess costs background
                    // work only (see crate::watch's module doc).
                    speculation.rearm(&project, state.clone());
                    // Session accounting counts this serve too -- an
                    // instantly-answered plain run is the LARGEST saving,
                    // not an exception to the ledger.
                    if let ClientResponse::RunResult(summary) = &mut response {
                        let elapsed_ms = request_started.elapsed().as_millis() as u64;
                        let (this_run, saved, runs) =
                            record_session_saving(&project, state.clone(), elapsed_ms).await;
                        summary.session_this_run_saved_ms = this_run;
                        summary.session_saved_ms = saved;
                        summary.session_runs = runs;
                    }
                    finalize_client_response(&project, &state, &mut response).await;
                    return response;
                }
            }
        }
    }
    // Targeted requests can be served as a filtered view of a stored PLAIN
    // speculation -- but only bare full-id targets, and only when the stored
    // run executed every one of them on this exact tree. `-k` and `-x` stay
    // out (different semantics a filter can't reproduce), as do `--all`
    // (is_targeted() is already false for it) and `--base-ref`. See
    // `Speculation::claim_targeted` for the full serve condition.
    if base_ref.is_none()
        && options.is_targeted()
        && options.extra_args.is_empty()
        && !options.exit_first
    {
        if let Ok(scan) = run::scan_changes(&project, None) {
            if let Some(hashes) = scan.scanned_hashes() {
                let fp = crate::watch::fingerprint(hashes);
                if let Some(mut response) = speculation
                    .claim_targeted(&project, &fp, &options.targets, worker_run_timeout())
                    .await
                {
                    if let ClientResponse::RunResult(summary) = &mut response {
                        summary.speculative = true;
                    }
                    speculation.rearm(&project, state.clone());
                    finalize_client_response(&project, &state, &mut response).await;
                    return response;
                }
            }
        }
    }
    let response = handle_run_with_options(
        project_path,
        base_ref,
        options.clone(),
        state.clone(),
        worker_run_timeout(),
        PoolConfig::from_env(),
    )
    .await;
    // Speculate after inline plain runs too, not only after file events: a
    // completed run leaves a known tree and a warm, idle pool, and the next
    // request (standing-failure re-run, or "0 selected" confirmation) is
    // computable right now. Non-plain shapes don't re-arm -- their post-run
    // state is not what a plain speculation would have produced, and only
    // plain requests can ever claim.
    if base_ref.is_none() && options.is_plain() {
        speculation.rearm(&project, state.clone());
    }
    let mut response = response;
    if base_ref.is_none() && options.is_plain() {
        if let ClientResponse::RunResult(summary) = &mut response {
            let elapsed_ms = request_started.elapsed().as_millis() as u64;
            let (this_run, saved, runs) =
                record_session_saving(&project, state.clone(), elapsed_ms).await;
            summary.session_this_run_saved_ms = this_run;
            summary.session_saved_ms = saved;
            summary.session_runs = runs;
        }
    }
    finalize_client_response(&project, &state, &mut response).await;
    response
}

/// The one place responses leave the daemon toward a client: applies
/// `run::finalize_client_summary` (background-resolved announcement,
/// reported-failing update, background-note delivery -- see its doc) against
/// the project's live graph and persists the result. Background paths
/// (speculative pre-runs, idle verification) call `handle_run_with_options`
/// directly and never come through here -- that asymmetry IS the fix: the
/// daemon may learn in the background, but "what the client has been shown"
/// only ever changes when a client is actually shown something.
///
/// A project absent from the state map (possible in theory for a claimed
/// response on a daemon that somehow never ran the full path) just skips the
/// bookkeeping -- the next real run repairs it.
async fn finalize_client_response(
    project: &Path,
    state: &ProjectState,
    response: &mut ClientResponse,
) {
    let ClientResponse::RunResult(summary) = response else {
        return;
    };
    let mut state = state.lock().await;
    let Some((_, graph)) = state.get_mut(project) else {
        return;
    };
    run::finalize_client_summary(graph, summary);
    // Persisted at the boundary, not left to the next run's save: a
    // `reported_failing` update held only in memory dies with the daemon and
    // re-mislabels every failure it tracked. `persist::save` skips the write
    // when nothing actually changed.
    let _ = crate::persist::save(project, graph);
}

/// This daemon's running "time saved" ledger, per project. See
/// `RunSummary::session_saved_ms` for the accounting rules and both
/// honesty clamps. Daemon-lifetime by design: "this session" means "since
/// this daemon started", which matches how agents experience a session.
fn session_ledger() -> &'static std::sync::Mutex<HashMap<PathBuf, (u64, u64)>> {
    static LEDGER: std::sync::OnceLock<std::sync::Mutex<HashMap<PathBuf, (u64, u64)>>> =
        std::sync::OnceLock::new();
    LEDGER.get_or_init(Default::default)
}

/// Add one plain run's saving to the ledger and return the project's new
/// totals. `(0, 0)` -- and no ledger entry -- until the graph's recorded
/// durations cover >=90% of its known tests: a half-measured suite must not
/// manufacture a baseline. The claim-path caller passes near-zero elapsed
/// (speculation answered instantly), which is exactly right: the saving IS
/// the full run the caller never waited for.
async fn record_session_saving(
    project: &Path,
    state: ProjectState,
    elapsed_ms: u64,
) -> (u64, u64, u64) {
    let estimate = {
        let mut state = state.lock().await;
        state
            .get_mut(&PathBuf::from(project))
            .and_then(|(_, graph)| full_suite_estimate_ms(graph))
    };
    let Some(full_suite_estimate_ms) = estimate else {
        return (0, 0, 0);
    };
    let saved = full_suite_estimate_ms.saturating_sub(elapsed_ms);
    let mut ledger = session_ledger().lock().expect("session ledger poisoned");
    let entry = ledger.entry(project.to_path_buf()).or_insert((0, 0));
    entry.0 += saved;
    entry.1 += 1;
    (saved, entry.0, entry.1)
}

/// The footer's baseline: what a full suite costs, as the sum of recorded
/// per-test durations. `None` -- no baseline, no accounting -- until
/// recorded durations cover >=90% of known tests, so a half-measured suite
/// never manufactures savings. Deliberately EXCLUDES pytest's own
/// startup/collection cost (it was never measured), which makes every
/// number this produces an understatement.
fn full_suite_estimate_ms(graph: &DependencyGraph) -> Option<u64> {
    let total = graph.test_count();
    let durations = graph.test_durations();
    if total == 0 || durations.len() * 10 < total * 9 {
        return None;
    }
    Some(durations.values().sum())
}

/// Entry point for `crate::watch`'s speculative pre-runs: the full production
/// path, minus the claim/arm logic above (a speculation must never claim
/// itself) and minus base_ref (speculation always asks the incremental
/// question, because that is the question the next `nitro run` will ask).
pub(crate) async fn handle_run_for_speculation(
    project_path: &str,
    state: SharedProjectState,
) -> ClientResponse {
    let response =
        handle_run_with_timeout(project_path, None, state.clone(), worker_run_timeout()).await;
    if let ClientResponse::RunResult(summary) = &response {
        record_background_run_note(&PathBuf::from(project_path), &state, summary, false).await;
    }
    response
}

/// Records what a BACKGROUND run just did (see
/// `DependencyGraph::last_background_run`), so the next client interaction
/// with an already-reacted-to tree can say what happened instead of a bare
/// "0 selected". Only the two background paths call this; a run a client is
/// waiting on needs no note about itself.
async fn record_background_run_note(
    project: &Path,
    state: &ProjectState,
    summary: &nitro_core::protocol::RunSummary,
    run_all: bool,
) {
    // A run that reacted to nothing explains nothing: re-arming on an
    // unchanged tree (the confirming pre-run after a claim) must not
    // overwrite the note that still describes the last REAL reaction.
    if !run_all && summary.selected == 0 {
        return;
    }
    let mut state = state.lock().await;
    let Some((_, graph)) = state.get_mut(project) else {
        return;
    };
    graph.record_background_run(nitro_core::protocol::BackgroundRunNote {
        changed_files: summary.changed_files.clone(),
        selected: summary.selected,
        failed: summary.failed,
        run_all,
    });
    let _ = crate::persist::save(project, graph);
}

/// At most this many failures are retried; past it, the edit is just broken
/// and a second run of a large failing set would double the worst case's
/// wall clock for nothing.
const MAX_FLAKE_RETRIES: usize = 10;

async fn quarantine_flaky_failures(
    project: &std::path::Path,
    mut response: nitro_core::protocol::WorkerResponse,
    standing_failures: &std::collections::HashSet<String>,
    worker_timeout: Duration,
) -> nitro_core::protocol::WorkerResponse {
    if matches!(
        std::env::var("NITRO_RETRIES").as_deref().map(str::trim),
        Ok("0")
    ) {
        return response;
    }
    if response.error.is_some() {
        return response;
    }
    let failed_ids: Vec<String> = response
        .results
        .iter()
        .filter(|r| !r.passed && r.executed && !standing_failures.contains(&r.id))
        .map(|r| r.id.clone())
        .collect();
    if failed_ids.is_empty() || failed_ids.len() > MAX_FLAKE_RETRIES {
        return response;
    }
    // A dedicated fresh process, shut down afterwards -- never the pool.
    let Ok(mut retry_worker) = crate::worker::WarmWorker::spawn(project).await else {
        return response;
    };
    let retry = tokio::time::timeout(
        worker_timeout,
        retry_worker.run_tests(Some(failed_ids.clone())),
    )
    .await;
    let _ = retry_worker.shutdown().await;
    let Ok(Ok(retry_response)) = retry else {
        return response;
    };
    if retry_response.error.is_some() {
        return response;
    }
    for retried in &retry_response.results {
        if retried.passed && retried.executed {
            if let Some(original) = response.results.iter_mut().find(|r| r.id == retried.id) {
                original.passed = true;
                original.flaky = true;
                original.failure_detail = None;
            }
        }
    }
    response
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
    handle_run_with_timeout(project_path, base_ref, state, worker_run_timeout()).await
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

/// The plain diff-selected run every existing caller and test means -- kept at
/// its original signature and delegating with default (empty) `RunOptions`.
async fn handle_run_with_config(
    project_path: &str,
    base_ref: Option<&str>,
    state: ProjectState,
    worker_timeout: Duration,
    pool_config: PoolConfig,
) -> ClientResponse {
    handle_run_with_options(
        project_path,
        base_ref,
        RunOptions::default(),
        state,
        worker_timeout,
        pool_config,
    )
    .await
}

async fn handle_run_with_options(
    project_path: &str,
    base_ref: Option<&str>,
    options: RunOptions,
    state: ProjectState,
    worker_timeout: Duration,
    mut pool_config: PoolConfig,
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
                message: format!("{}: {e}", run::CHANGED_FILES_SCAN_ERROR),
            }
        }
    };

    let mut state = state.lock().await;
    if !state.contains_key(&path) {
        let pool = match WorkerPool::spawn(&path, "nitrod").await {
            Ok(p) => p,
            Err(e) => {
                return ClientResponse::Error {
                    message: format!("{}: {e}", run::WORKER_START_ERROR),
                }
            }
        };
        state.insert(path.clone(), (pool, crate::persist::load(&path)));
    }
    let (pool, graph) = state.get_mut(&path).unwrap();
    // Snapshot recorded durations for the partitioner while the graph is in
    // scope -- the pool deliberately has no graph access (see its module doc),
    // and by dispatch time the graph borrow has ended. Scheduling metadata
    // only; an empty map just means count-balanced partitions.
    pool_config.durations = graph.test_durations().clone();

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
    // `plan` is also where the result cache is consulted -- see its doc for the
    // ordering that makes that safe, and for why this is the only call site.
    // `RunPlan::AllCached` is the case where nothing is left to execute at all, so
    // no worker is contacted and no timeout applies.
    let targeted = options.is_targeted();
    // The "why" behind a selective run, computed from the same helper
    // `select` itself uses (see `run::changed_files_in`). Attached to the
    // summary only on selective outcomes below -- fallback runs already name
    // their cause, and targeted/--all runs weren't selected by the diff.
    let changed_for_explanation = if targeted || options.run_all {
        Vec::new()
    } else {
        run::changed_files_in(&scan, graph)
    };
    let selection = run::select(&scan, graph);
    // For `--all`, the selective plan is still computed -- not to run it, but to
    // judge afterwards whether a new failure is one a plain `nitro run` would
    // have caught anyway (an ordinary failing edit) or one selection would have
    // MISSED (the trust ledger's alarm case). `None` here means "no miss is
    // possible": either this isn't an `--all` run, or plain selection would
    // have fallen back to running everything.
    let would_have_run: Option<std::collections::HashSet<String>> =
        if options.run_all && selection.fallback_reason.is_none() {
            Some(selection.test_ids.iter().cloned().collect())
        } else {
            None
        };
    let (test_ids, fallback_reason, cached_ids) = if options.run_all {
        // A forced full run: selection and the result cache are both bypassed
        // on purpose -- the entire point is an execution nothing was skipped
        // from. The graph still learns from it exactly like any fallback run.
        (
            None,
            Some("--all: full verified run requested".to_string()),
            Vec::new(),
        )
    } else if targeted {
        // Target passthrough: run exactly the agent's chosen subset on the
        // warm pool. Selection and the cache are bypassed; the run is applied
        // WITHOUT advancing the baseline (see `apply_run_result`'s doc) so the
        // next plain run still selects everything this subset didn't cover.
        let ids = if options.targets.is_empty() {
            None
        } else {
            Some(options.targets.clone())
        };
        (ids, None, Vec::new())
    } else {
        match run::plan(selection, graph, scan.scanned_hashes()) {
            RunPlan::NothingToRun => {
                return run::nothing_to_run(&path, graph, scan.scanned_hashes())
            }
            RunPlan::AllCached(ids) => {
                let mut response = run::all_cached(&path, graph, scan.scanned_hashes(), ids);
                if let ClientResponse::RunResult(summary) = &mut response {
                    summary.changed_files = changed_for_explanation;
                }
                return response;
            }
            RunPlan::Fallback(reason) => (None, Some(reason), Vec::new()),
            RunPlan::Selective { to_run, cached_ids } => (Some(to_run), None, cached_ids),
        }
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
    // Which tests were dispatched into a run whose outcomes never came back is
    // read off the POOL in the error arms below (`WorkerPool::dispatched`), not
    // from `test_ids` here. A fallback run passes `None` and yet can now be
    // partitioned across workers -- the pool derives its IDs from a live pytest
    // collection this function never sees -- so `test_ids` is no longer a complete
    // record of what was dispatched. The pool records it at dispatch time instead.
    // `-x` joins the dispatch arguments here, NOT in `options.extra_args`:
    // it must modify the run (stop early) without having switched it into
    // targeted mode above.
    let mut dispatch_args = options.extra_args.clone();
    if options.exit_first {
        dispatch_args.push("-x".to_string());
    }
    let timeout_result = tokio::time::timeout(
        worker_timeout,
        pool.run_tests_with_args(test_ids, &dispatch_args, &pool_config),
    )
    .await;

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
            //
            // Eviction hands back the owned `(pool, graph)`, which is what lets the
            // cached passes of everything this run dispatched be wiped and persisted
            // before the graph is discarded -- a pooled run can have received a real
            // failure from one worker and then been failed by another, and that
            // observation must not be lost while a stale passing fingerprint
            // survives. See `run::invalidate_dispatched`. Dropping the pool still
            // kills every process in it.
            if let Some((pool, mut graph)) = state.remove(&path) {
                run::invalidate_dispatched(&path, &mut graph, pool.dispatched());
            }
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
            //
            // Same cache wipe as the arm above, and for the same reason: a cancelled
            // pooled run may already have read a real failure out of one worker
            // before another one hung, and that observation dies with the cancelled
            // future. Every dispatched test's outcome is unknown here, and unknown
            // resolves toward running.
            if let Some((pool, mut graph)) = state.remove(&path) {
                run::invalidate_dispatched(&path, &mut graph, pool.dispatched());
            }
            return ClientResponse::Error {
                message: format!(
                    "worker run timed out after {}s -- the nitro_worker process may be wedged",
                    worker_timeout.as_secs()
                ),
            };
        }
    };

    // Flake quarantine, before anything is recorded: each failed test gets ONE
    // retry, alone, in a FRESH worker process. A genuine edit-caused failure
    // fails both times and reports exactly as before; a failure the suite
    // cannot reproduce in a clean process (test-order dependence, leaked
    // module state, timing) flips to a labeled flaky pass -- reported, kept
    // out of the failure signal an agent acts on, and barred from the pass
    // cache (see `run.rs`). The fresh process is the point: retrying in the
    // pooled worker would re-run under the same leaked state that may have
    // caused the failure. Bounded to a handful of failures so a genuinely
    // broken edit (hundreds of failures) never pays a second full run.
    // `NITRO_RETRIES=0` disables.
    //
    // Only NEWLY failing tests are eligible. A standing failure already got
    // its fresh-process retry the run it first failed; it is genuinely
    // failing, and re-retrying it would pay a full worker spawn on EVERY run
    // for as long as the suite stays red -- measured as a dominant fixed
    // cost on small suites walked across red history.
    let standing_failures: std::collections::HashSet<String> =
        graph.known_failing().cloned().collect();
    let worker_response =
        quarantine_flaky_failures(&path, worker_response, &standing_failures, worker_timeout).await;

    // On a targeted run the "missing" IDs are targets a person (or agent) just
    // typed, not graph-internal stale IDs -- surface them instead of letting a
    // typo'd path read as a clean "0 selected, 0 failed".
    let requested_missing: Vec<String> = if targeted {
        worker_response.missing_test_ids.clone()
    } else {
        Vec::new()
    };

    // Prune, record, persist, and build the final response -- exactly the same
    // way `nitro-cli`'s one-shot CI path does for its own `WorkerResponse`. See
    // `run::apply_run_result`'s doc for why this is factored out rather than
    // inlined here a second time. `!targeted` is the no-baseline-advance safety
    // hinge -- see that doc's first paragraph. An `-x` run that actually
    // stopped early (any failure, including one the quarantine later relabeled
    // flaky -- pytest had already stopped by then) additionally must not
    // advance: every selected test after the stop never ran.
    let stopped_early =
        options.exit_first && worker_response.results.iter().any(|r| !r.passed || r.flaky);
    let mut response = run::apply_run_result(
        &path,
        graph,
        worker_response,
        scan.working_tree(),
        fallback_reason,
        cached_ids,
        !targeted && !stopped_early,
    );

    if options.run_all {
        response = run::score_full_run(&path, graph, response, would_have_run.as_ref());
    }
    if !requested_missing.is_empty() {
        if let ClientResponse::RunResult(summary) = &mut response {
            summary.missing_targets = requested_missing;
        }
    }
    if let ClientResponse::RunResult(summary) = &mut response {
        if summary.fallback_reason.is_none() {
            summary.changed_files = changed_for_explanation;
        }
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use nitro_core::protocol::{ClientRequest, ClientResponse, RunSummary};
    use std::fs;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::UnixStream;

    /// The session ledger's honesty rules, pinned: no baseline until >=90% of
    /// known tests have recorded durations; savings clamp at zero; totals
    /// accumulate per project. Exercised on the pure pieces
    /// (`full_suite_estimate_ms` + the ledger arithmetic) because building a
    /// `ProjectState` entry needs a real spawned worker pool.
    #[test]
    fn session_savings_require_a_measured_baseline_and_accumulate() {
        // Fully measured: two tests at 5s each -> 10s baseline.
        let mut graph = DependencyGraph::new();
        graph.record_coverage("tests/test_a.py::test_a", &["src/a.py".to_string()]);
        graph.record_coverage("tests/test_b.py::test_b", &["src/b.py".to_string()]);
        graph.record_duration("tests/test_a.py::test_a", 5000);
        graph.record_duration("tests/test_b.py::test_b", 5000);
        assert_eq!(full_suite_estimate_ms(&graph), Some(10_000));

        // Half-measured (1 of 2 recorded): below the 90% bar, no baseline,
        // no manufactured savings.
        let mut graph = DependencyGraph::new();
        graph.record_coverage("tests/test_a.py::test_a", &["src/a.py".to_string()]);
        graph.record_coverage("tests/test_b.py::test_b", &["src/b.py".to_string()]);
        graph.record_duration("tests/test_a.py::test_a", 5000);
        assert_eq!(full_suite_estimate_ms(&graph), None);

        // Empty graph: no baseline.
        assert_eq!(full_suite_estimate_ms(&DependencyGraph::new()), None);

        // Ledger arithmetic on the process-global map, unique key per test:
        // accumulates across runs, and a run SLOWER than its baseline (cold
        // spawn, tiny suite) clamps to zero saved but still counts -- the
        // footer must never go negative and never inflate.
        let key = PathBuf::from("/session-ledger-test/arithmetic");
        for (estimate, elapsed, expect) in [
            (10_000u64, 400u64, (9600u64, 9600u64, 1u64)),
            (10_000, 400, (9600, 19_200, 2)),
            (100, 5000, (0, 19_200, 3)),
        ] {
            let saved = estimate.saturating_sub(elapsed);
            let mut ledger = session_ledger().lock().unwrap();
            let entry = ledger.entry(key.clone()).or_insert((0, 0));
            entry.0 += saved;
            entry.1 += 1;
            assert_eq!((saved, entry.0, entry.1), expect);
        }
    }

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
            targets: vec![],
            extra_args: vec![],
            run_all: false,
            exit_first: false,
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
            targets: vec![],
            extra_args: vec![],
            run_all: false,
            exit_first: false,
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

        // Edit test_foo.py again so the third call has a real change to react to.
        // Run 2 recorded the tree's hashes, so without this the post-restart call
        // would correctly select nothing and prove nothing about the prune.
        //
        // It has to be a change to the test's own BODY. Appending a comment (what
        // this used to do) no longer selects anything at all now that selection
        // compares the regions a test depends on rather than the whole file --
        // which is the point of that change, and makes an inert touch useless as a
        // way to force a run.
        fs::write(
            dir.join("test_foo.py"),
            "from foo import add, sub\n\ndef test_add():\n    assert add(2, 1) == 3\n",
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
        write_wide_fixture_project_without_git(dir, files, per_file);
        git_init_and_commit(dir);
    }

    /// The same fixture, but leaving the git repository to the caller -- for tests
    /// that need the repo (and any packaging anchor) to live in a PARENT directory
    /// rather than in the project directory itself.
    fn write_wide_fixture_project_without_git(
        dir: &std::path::Path,
        files: usize,
        per_file: usize,
    ) {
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
            file_atomic_split: false,
            durations: HashMap::new(),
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
            // recording coverage for every test. Since fallback runs are pooled too
            // (see `a_pooled_fallback_run_produces_exactly_the_same_results_and_coverage_as_the_sequential_one`),
            // this step already differs between the two arms -- which is fine and
            // in fact useful here: the selective run compared below therefore starts
            // from a graph each arm built its own way.
            match handle_run_with_config(
                &project_path,
                None,
                state.clone(),
                timeout,
                config.clone(),
            )
            .await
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

            match handle_run_with_config(
                &project_path,
                None,
                state.clone(),
                timeout,
                config.clone(),
            )
            .await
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

    /// A pool config wide enough that a 36-test / 6-file fixture genuinely has to
    /// be split, without depending on how many cores the machine running the tests
    /// happens to have.
    fn forced_pool_config() -> PoolConfig {
        PoolConfig {
            max_workers: 4,
            min_tests_for_pool: 12,
            min_tests_per_worker: 6,
            file_atomic_split: false,
            durations: HashMap::new(),
        }
    }

    /// THE LOAD-BEARING PROOF for parallel execution of a FALLBACK run -- the
    /// counterpart of the selective-run equivalence test above, and the one that
    /// matters most in practice, because a full-suite fallback is where nitro
    /// spends the overwhelming majority of its remaining time.
    ///
    /// A fallback carries no selected IDs. To spread it over a pool the pool has to
    /// produce a list itself, and it does that by asking pytest, live, what it would
    /// run right now (see `crate::pool`'s module doc for why nothing remembered may
    /// be used instead). This test is what pins that the substitution changed
    /// nothing observable: two byte-identical projects, the first (falling back) run
    /// driven through each, one on a forced pool and one on the single-worker path,
    /// then every observable compared -- the client-visible summary, each test's
    /// pass/fail outcome, and per-test coverage as it landed in the persisted
    /// `.nitro/graph.json`.
    ///
    /// The fixture is half-failing by construction, so an outcome attributed to the
    /// wrong test shows up; with all-green results, swapping two tests' verdicts
    /// would be invisible.
    #[tokio::test]
    async fn a_pooled_fallback_run_produces_exactly_the_same_results_and_coverage_as_the_sequential_one(
    ) {
        let files = 6;
        let per_file = 6;
        let expected_total = files * per_file;

        let root = std::env::temp_dir().join(format!(
            "nitrod-server-fallback-equivalence-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let pooled_dir = root.join("pooled");
        let single_dir = root.join("single");
        write_wide_fixture_project(&pooled_dir, files, per_file);
        write_wide_fixture_project(&single_dir, files, per_file);

        let timeout = std::time::Duration::from_secs(120);
        let mut summaries = Vec::new();
        for (dir, config) in [
            (&pooled_dir, forced_pool_config()),
            (&single_dir, PoolConfig::single()),
        ] {
            let project_path = dir.to_string_lossy().to_string();
            let state: ProjectState = Arc::new(Mutex::new(HashMap::new()));

            // The first run for a project has no recorded coverage at all, so every
            // file reads as unknown and the safety invariant fires: this IS the
            // fallback path, reached the way real runs reach it.
            match handle_run_with_config(
                &project_path,
                None,
                state.clone(),
                timeout,
                config.clone(),
            )
            .await
            {
                ClientResponse::RunResult(r) => {
                    assert!(
                        r.fallback_reason.is_some(),
                        "the first run must fall back, or this test is not exercising the fallback path at all: {r:?}"
                    );
                    assert_eq!(
                        r.selected, expected_total,
                        "a fallback must run every test in the project, pooled or not: {r:?}"
                    );
                    summaries.push(r);
                }
                ClientResponse::Error { message: e } => {
                    panic!("expected a RunResult for the fallback run, got error: {e}")
                }
            }

            let locked = state.lock().await;
            let (pool, _) = locked
                .get(&PathBuf::from(&project_path))
                .expect("the project must still be in state");
            if config.max_workers > 1 {
                assert!(
                    pool.size() > 1,
                    "the pooled arm must actually have partitioned the fallback across several processes, \
                     otherwise this test compares the sequential path to itself; got {} worker(s)",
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
            "a pooled fallback must report exactly what the sequential fallback reports -- same selected \
             count, same pass/fail per test, same failure set, same fallback reason. pooled={pooled:?} \
             single={single:?}"
        );
        assert_eq!(
            pooled.failed,
            expected_total / 2,
            "sanity: the fixture is half failing, so the comparison above has teeth"
        );
        assert_eq!(
            persisted_coverage(&pooled_dir),
            persisted_coverage(&single_dir),
            "coverage merged from several pool workers must land in the persisted graph exactly as one \
             sequential worker's would -- same tests, same files per test, nothing dropped, duplicated, or \
             attributed to the wrong test"
        );
        assert_eq!(
            persisted_coverage(&pooled_dir).len(),
            expected_total,
            "sanity: every test must have persisted coverage, otherwise the comparison above is vacuous"
        );
    }

    /// The completeness proof, and the reason a pooled fallback partitions a LIVE
    /// collection rather than anything the graph remembers.
    ///
    /// After a first run has built a full graph, a brand-new test file, a
    /// brand-new SOURCE module it imports, and a brand-new test function inside
    /// an already-known file are all added. The unknown source module is what
    /// forces the fallback (a new `test_*.py` alone no longer does -- it narrows
    /// to running itself; see `is_test_file_path`'s gate in `graph.rs`), and a
    /// pooled fallback must still run both new tests -- which it can only do if
    /// its list came from pytest's own discovery at that moment.
    ///
    /// Partitioning against the graph's remembered test IDs would pass every other
    /// test in this file and silently drop exactly these two, turning a complete
    /// fallback into an incomplete one. That is the specific failure this asserts
    /// cannot happen.
    #[tokio::test]
    async fn a_pooled_fallback_runs_tests_that_did_not_exist_when_the_graph_was_built() {
        let dir = std::env::temp_dir().join(format!(
            "nitrod-server-fallback-new-tests-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        write_wide_fixture_project(&dir, 6, 6);
        let project_path = dir.to_string_lossy().to_string();

        let state: ProjectState = Arc::new(Mutex::new(HashMap::new()));
        let timeout = std::time::Duration::from_secs(120);
        let config = forced_pool_config();

        match handle_run_with_config(&project_path, None, state.clone(), timeout, config.clone())
            .await
        {
            ClientResponse::RunResult(r) => assert_eq!(r.selected, 36, "{r:?}"),
            ClientResponse::Error { message: e } => panic!("expected a RunResult, got error: {e}"),
        }

        // A whole new test file the graph has never seen, importing a brand-new
        // SOURCE module -- the unknown source file is the fallback trigger now
        // that a lone new test file narrows to running itself instead.
        fs::write(
            dir.join("brand_new_helper.py"),
            "def helper_step(n):\n    return n + 1\n",
        )
        .unwrap();
        let mut new_file = String::from("from brand_new_helper import helper_step\n\n");
        for test in 0..6 {
            new_file.push_str(&format!(
                "def test_brand_new_{test}():\n    assert helper_step(1) == 2\n\n"
            ));
        }
        fs::write(dir.join("test_brand_new.py"), new_file).unwrap();

        // ...and a new test function appended to a file the graph DOES know, which
        // is the subtler half: the file is known, so nothing about it looks new.
        let mut existing = fs::read_to_string(dir.join("test_mod0.py")).unwrap();
        existing.push_str("def test_appended_later():\n    assert step(1) == 2\n\n");
        fs::write(dir.join("test_mod0.py"), existing).unwrap();

        match handle_run_with_config(&project_path, None, state.clone(), timeout, config.clone())
            .await
        {
            ClientResponse::RunResult(r) => {
                assert!(
                    r.fallback_reason.is_some(),
                    "the new SOURCE module is unknown to the graph, so this run must fall back: {r:?}"
                );
                assert_eq!(
                    r.selected, 43,
                    "a pooled fallback must run all 36 known tests PLUS the 6 in the new file PLUS the one \
                     appended to a known file -- a list taken from the graph's memory instead of from a live \
                     collection would have run only the 36 it already knew about: {r:?}"
                );
            }
            ClientResponse::Error { message: e } => {
                panic!("expected a RunResult for the second fallback run, got error: {e}")
            }
        }

        let locked = state.lock().await;
        let (pool, _) = locked.get(&PathBuf::from(&project_path)).unwrap();
        assert!(
            pool.size() > 1,
            "this must have been a pooled fallback for the assertion above to mean anything, got {} worker(s)",
            pool.size()
        );

        let covered: Vec<String> = persisted_coverage(&dir)
            .into_iter()
            .map(|(test, _)| test)
            .collect();
        for new_id in [
            "test_brand_new.py::test_brand_new_0",
            "test_mod0.py::test_appended_later",
        ] {
            assert!(
                covered.contains(&new_id.to_string()),
                "the new test must have real coverage recorded from that run, not merely have been counted: \
                 {covered:?}"
            );
        }
    }

    /// The safety proof: when the live collection pass cannot be trusted, the run
    /// must go back to the sequential `test_ids: None` path rather than partition
    /// whatever partial list the collection managed to gather.
    ///
    /// A file with a syntax error makes pytest's collection fail. The worker reports
    /// that the collected list is untrustworthy, and the pool must then hand pytest
    /// no targets at all and let it behave exactly as it did before this feature
    /// existed -- which here means surfacing the breakage as an error, identically
    /// to the single-worker arm.
    ///
    /// `pool.size() == 1` is the load-bearing assertion, not the error message: it
    /// is the observable that distinguishes "declined to partition" from "partitioned
    /// a bad list and happened to fail anyway". Had the pool trusted the partial
    /// collection it would have grown to run it.
    #[tokio::test]
    async fn a_fallback_whose_live_collection_cannot_be_trusted_runs_sequentially() {
        let root = std::env::temp_dir().join(format!(
            "nitrod-server-fallback-bad-collection-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let pooled_dir = root.join("pooled");
        let single_dir = root.join("single");

        let timeout = std::time::Duration::from_secs(120);
        let mut messages = Vec::new();
        for (dir, config) in [
            (&pooled_dir, forced_pool_config()),
            (&single_dir, PoolConfig::single()),
        ] {
            // Big enough that a trustworthy collection WOULD have been partitioned,
            // so declining to is a real decision and not just the small-batch floor.
            write_wide_fixture_project(dir, 6, 6);
            fs::write(
                dir.join("test_unparseable.py"),
                "def test_broken(:\n    pass\n",
            )
            .unwrap();

            let project_path = dir.to_string_lossy().to_string();
            let state: ProjectState = Arc::new(Mutex::new(HashMap::new()));

            match handle_run_with_config(&project_path, None, state.clone(), timeout, config.clone()).await {
                ClientResponse::RunResult(r) => panic!(
                    "a suite pytest cannot collect must not report a clean run -- that is the pre-existing \
                     behaviour this path must preserve: {r:?}"
                ),
                ClientResponse::Error { message } => messages.push(message),
            }

            let locked = state.lock().await;
            let (pool, _) = locked.get(&PathBuf::from(&project_path)).unwrap();
            assert_eq!(
                pool.size(),
                1,
                "an untrustworthy collection must never be partitioned -- the pool must have declined to grow \
                 and run the original 'no targets, let pytest discover' command instead; got {} worker(s)",
                pool.size()
            );
        }

        assert_eq!(
            messages[0], messages[1],
            "the pooled configuration must report exactly what the single-worker one reports for a suite that \
             cannot be collected"
        );
    }

    /// THE REGRESSION TEST for the worst defect this feature could have shipped.
    ///
    /// pytest node IDs are relative to ROOTDIR, and rootdir is found by walking the
    /// working directory's ANCESTORS for an inifile anchor. Put a `pyproject.toml`
    /// one level above the project -- an ordinary monorepo sub-package, and
    /// `nitro run` uses `PathBuf::from(".")`, so this is wherever a user happens to
    /// stand -- and the probe's IDs come back as `sub/test_mod0.py::test_m0_0`
    /// while the worker's cwd is `sub/`.
    ///
    /// Dispatching those as targets found nothing, pytest exited 4, and the
    /// stale-ID self-heal then confirmed every single test in the project GONE,
    /// because `os.path.exists("sub/test_mod0.py")` is false from `sub/`. The
    /// daemon obeyed: it pruned the entire graph, advanced the file-hash baseline
    /// as though the edit had been tested, and returned a clean
    /// `selected: 0, passed: 0, failed: 0` -- hiding all 18 real failures. With the
    /// graph then empty, every later run fell back, probed, and did it again.
    /// Permanently, silently, and looking healthy the whole time.
    ///
    /// The sequential fallback this feature replaces was IMMUNE to all of that,
    /// because it names no IDs, so nothing can fail to resolve. That is what makes
    /// this the one place the bug was intolerable rather than merely bad: the
    /// fallback is the mechanism the system recovers THROUGH.
    ///
    /// The assertion is deliberately about RESULTS, not about which path was taken:
    /// the pooled arm must report exactly what the sequential arm reports. Whether a
    /// future fix achieves that by declining to partition or by making the IDs
    /// addressable is not this test's business -- being complete is.
    #[tokio::test]
    async fn a_fallback_is_still_complete_when_pytests_rootdir_is_above_the_project_directory() {
        let files = 6;
        let per_file = 6;
        let expected_total = files * per_file;

        let root = std::env::temp_dir().join(format!(
            "nitrod-server-fallback-rootdir-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);

        let timeout = std::time::Duration::from_secs(120);
        let mut summaries = Vec::new();
        for (arm, config) in [
            ("pooled", forced_pool_config()),
            ("single", PoolConfig::single()),
        ] {
            // The monorepo shape: the packaging anchor and the git repo live at the
            // top, the project nitro is pointed at is a sub-package below it.
            let outer = root.join(arm);
            let project = outer.join("sub");
            fs::create_dir_all(&project).unwrap();
            write_wide_fixture_project_without_git(&project, files, per_file);
            fs::write(
                outer.join("pyproject.toml"),
                "[project]\nname = \"outer\"\nversion = \"0.1\"\n",
            )
            .unwrap();
            git_init_and_commit(&outer);

            let project_path = project.to_string_lossy().to_string();
            let state: ProjectState = Arc::new(Mutex::new(HashMap::new()));

            match handle_run_with_config(
                &project_path,
                None,
                state.clone(),
                timeout,
                config.clone(),
            )
            .await
            {
                ClientResponse::RunResult(r) => {
                    assert!(
                        r.fallback_reason.is_some(),
                        "{arm}: the first run must fall back: {r:?}"
                    );
                    assert_eq!(
                        r.selected, expected_total,
                        "{arm}: a fallback must run every test in the project. Zero here is the silent \
                         catastrophe this test exists for: the whole suite reported deleted, the graph \
                         pruned, the hash baseline advanced, and a clean result returned: {r:?}"
                    );
                    summaries.push(r);
                }
                ClientResponse::Error { message: e } => {
                    panic!("{arm}: expected a RunResult, got error: {e}")
                }
            }
        }

        let pooled = &summaries[0];
        let single = &summaries[1];
        assert_eq!(
            pooled.failed,
            expected_total / 2,
            "the pooled arm must surface all {} real failures, not hide them behind an empty run: {pooled:?}",
            expected_total / 2
        );
        assert_eq!(
            comparable(pooled),
            comparable(single),
            "in a rootdir-above-cwd project a pooled fallback must report exactly what the sequential \
             fallback reports. pooled={pooled:?} single={single:?}"
        );
        assert_eq!(
            persisted_coverage(&root.join("pooled").join("sub")).len(),
            expected_total,
            "and every test must still have coverage persisted -- an emptied graph is how this defect \
             perpetuated itself across runs"
        );
    }

    /// The other half of the rootdir fix: it must not fire on the ordinary layout.
    ///
    /// A project with its OWN `pyproject.toml` has rootdir == cwd and perfectly
    /// addressable IDs. If the addressability check were too blunt it would route
    /// every such project to the sequential path, silently disabling this whole
    /// feature everywhere while every other test still passed. `pool.size() > 1` is
    /// what pins that it did not.
    #[tokio::test]
    async fn a_project_holding_its_own_pyproject_toml_still_pools_its_fallback() {
        let dir = std::env::temp_dir().join(format!(
            "nitrod-server-fallback-own-rootdir-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        write_wide_fixture_project_without_git(&dir, 6, 6);
        fs::write(
            dir.join("pyproject.toml"),
            "[project]\nname = \"inner\"\nversion = \"0.1\"\n",
        )
        .unwrap();
        git_init_and_commit(&dir);

        let project_path = dir.to_string_lossy().to_string();
        let state: ProjectState = Arc::new(Mutex::new(HashMap::new()));

        match handle_run_with_config(
            &project_path,
            None,
            state.clone(),
            std::time::Duration::from_secs(120),
            forced_pool_config(),
        )
        .await
        {
            ClientResponse::RunResult(r) => assert_eq!(r.selected, 36, "{r:?}"),
            ClientResponse::Error { message: e } => panic!("expected a RunResult, got error: {e}"),
        }

        let locked = state.lock().await;
        let (pool, _) = locked.get(&PathBuf::from(&project_path)).unwrap();
        assert!(
            pool.size() > 1,
            "a project whose rootdir IS its own directory must still get a pooled fallback -- an \
             addressability check that rejects this would disable the feature everywhere while looking \
             fine; got {} worker(s)",
            pool.size()
        );
    }

    /// The second, independent layer, exercised end to end rather than only as a
    /// pure function: when a partitioned fallback comes back CONTRADICTING the
    /// collection that planned it, the pool must throw that answer away and run the
    /// suite sequentially instead of letting it prune the graph.
    ///
    /// Provoked with a `conftest.py` that rewrites every collected item's node ID to
    /// a name that does not exist, while leaving the FILE part real. That slips past
    /// the addressability check on purpose -- the file resolves fine -- so what is
    /// being tested here is genuinely the second layer and not the first. The probe
    /// then reports IDs that pytest cannot resolve when they come back as targets,
    /// which is exactly the signature of the rootdir defect: exit 4, every ID
    /// "confirmed stale", zero results, no error.
    ///
    /// Without the cross-check this run reports `selected: 0` and empties the graph.
    /// With it, the contradiction is refused and the sequential fallback produces
    /// the real answer.
    #[tokio::test]
    async fn a_fallback_whose_run_contradicts_its_own_probe_is_discarded_and_re_run_sequentially() {
        let dir = std::env::temp_dir().join(format!(
            "nitrod-server-fallback-contradiction-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        write_wide_fixture_project_without_git(&dir, 6, 6);
        // Real file part, unresolvable name part, and still one distinct ID per test
        // (a suffix, not a replacement -- collapsing them onto one name per file
        // would make the coverage assertion below measure the fixture rather than
        // the fix). `_nodeid` is what `item.nodeid` reads, so the probe reports
        // these and the dispatch cannot match any of them.
        fs::write(
            dir.join("conftest.py"),
            "def pytest_collection_modifyitems(items):\n\
             \x20   for item in items:\n\
             \x20       item._nodeid = item.nodeid + '_does_not_exist'\n",
        )
        .unwrap();
        git_init_and_commit(&dir);

        let project_path = dir.to_string_lossy().to_string();
        let state: ProjectState = Arc::new(Mutex::new(HashMap::new()));

        let summary = match handle_run_with_config(
            &project_path,
            None,
            state.clone(),
            std::time::Duration::from_secs(180),
            forced_pool_config(),
        )
        .await
        {
            ClientResponse::RunResult(r) => r,
            ClientResponse::Error { message: e } => panic!("expected a RunResult, got error: {e}"),
        };

        assert_eq!(
            summary.selected, 36,
            "the contradictory partitioned result must be discarded and the suite re-run sequentially, \
             which runs everything: {summary:?}"
        );
        assert_eq!(
            summary.failed, 18,
            "and the real failures must surface rather than being erased with the discarded result: \
             {summary:?}"
        );
        assert_eq!(
            persisted_coverage(&dir).len(),
            36,
            "the graph must be intact -- believing the contradiction would have pruned every test out \
             of it"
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

        match handle_run_with_config(&project_path, None, state.clone(), timeout, config.clone())
            .await
        {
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

        match handle_run_with_config(&project_path, None, state.clone(), timeout, config.clone())
            .await
        {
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

        match handle_run_with_config(&project_path, None, state.clone(), timeout, config.clone())
            .await
        {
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
                handle_run_with_config(&project_path, None, state.clone(), timeout, config.clone())
                    .await;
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
            file_atomic_split: false,
            durations: HashMap::new(),
        };
        let single_config = PoolConfig::single();

        // ---- CPU-bound: 36 tests, ~100ms of real arithmetic each ----
        let cpu_single = root.join("cpu-single");
        let cpu_pooled = root.join("cpu-pooled");
        write_cpu_bound_fixture(&cpu_single, 6, 6, 1_500_000);
        write_cpu_bound_fixture(&cpu_pooled, 6, 6, 1_500_000);

        let single_times = time_selective_runs(&cpu_single, single_config.clone(), 3).await;
        let pooled_times = time_selective_runs(&cpu_pooled, pooled_config.clone(), 3).await;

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

        let trivial_single_times =
            time_selective_runs(&trivial_single, single_config.clone(), 3).await;
        let trivial_pooled_times =
            time_selective_runs(&trivial_pooled, pooled_config.clone(), 3).await;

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

    /// A fixture whose tests live outside a package that they import from, so that
    /// touching `pkg/__init__.py` genuinely trips the safety fallback.
    ///
    /// That is not a contrivance, it is the real-world case this whole feature
    /// exists for. `pkg/__init__.py`'s lines execute at IMPORT time, and this
    /// worker's coverage tracer is started at `pytest_runtestloop` -- after
    /// collection and therefore after every test module (and everything it imports)
    /// has already been imported. So no test ever records coverage for it, it never
    /// enters the graph's `known_files`, and any edit to it is an unknown changed
    /// file: `impacted_tests` cannot say what it affects and correctly falls back to
    /// running everything.
    fn write_package_fixture(
        dir: &std::path::Path,
        files: usize,
        per_file: usize,
        burn_iterations: u64,
    ) {
        fs::create_dir_all(dir.join("pkg")).unwrap();
        fs::write(dir.join("pkg").join("__init__.py"), "VERSION = 1\n").unwrap();
        fs::write(
            dir.join("pkg").join("step.py"),
            "def step(n):\n    return n + 1\n",
        )
        .unwrap();
        for file in 0..files {
            let mut src = String::from("from pkg.step import step\n\n");
            for test in 0..per_file {
                src.push_str(&format!(
                    "def test_m{file}_{test}():\n    total = 0\n    for i in range({burn_iterations}):\n        total += i * i\n    assert step(total) == total + 1\n\n"
                ));
            }
            fs::write(dir.join(format!("test_mod{file}.py")), src).unwrap();
        }
        git_init_and_commit(dir);
    }

    /// Drives one project through a warm-up fallback plus `timed_runs` more
    /// fallbacks, each triggered by a real edit to `pkg/__init__.py`, returning each
    /// timed run's wall clock.
    ///
    /// Run 1 is untimed: it is the run that builds the graph and leaves the primary
    /// worker warm, so the timed runs compare like with like. Every timed run is
    /// asserted to really be a fallback that really ran every test -- a benchmark
    /// that quietly measured a selective run, or an incomplete one, would be worse
    /// than no benchmark.
    async fn time_fallback_runs(
        dir: &std::path::Path,
        config: PoolConfig,
        timed_runs: usize,
        expected_total: usize,
    ) -> Vec<Duration> {
        let project_path = dir.to_string_lossy().to_string();
        let state: ProjectState = Arc::new(Mutex::new(HashMap::new()));
        let timeout = Duration::from_secs(600);

        match handle_run_with_config(&project_path, None, state.clone(), timeout, config.clone())
            .await
        {
            ClientResponse::RunResult(r) => {
                assert_eq!(r.selected, expected_total, "warm-up run: {r:?}")
            }
            ClientResponse::Error { message: e } => panic!("warm-up run failed: {e}"),
        }

        let mut timings = Vec::new();
        for run in 0..timed_runs {
            fs::write(
                dir.join("pkg").join("__init__.py"),
                format!("VERSION = {}\n", run + 2),
            )
            .unwrap();
            let started = std::time::Instant::now();
            let response =
                handle_run_with_config(&project_path, None, state.clone(), timeout, config.clone())
                    .await;
            timings.push(started.elapsed());
            match response {
                ClientResponse::RunResult(r) => {
                    assert!(
                        r.fallback_reason.is_some(),
                        "a timed run must really be a fallback: {r:?}"
                    );
                    assert_eq!(
                        r.selected, expected_total,
                        "a timed fallback must really have run everything: {r:?}"
                    );
                }
                ClientResponse::Error { message: e } => panic!("timed run failed: {e}"),
            }
        }
        timings
    }

    /// The cost of the live collection pass alone -- the overhead a pooled fallback
    /// adds before any parallelism can start paying for it. Measured directly rather
    /// than inferred from a difference of run times, so it can be reported honestly.
    ///
    /// Returns TWO numbers, because they are very different and only one of them is
    /// representative:
    ///
    /// - the FIRST probe in a worker process, which is also the first `pytest.main()`
    ///   that process has ever run, so it carries pytest's own one-off startup
    ///   (plugin manager, config, conftest loading) on top of the collection itself;
    /// - a probe on a worker that has already completed a full run, which is the
    ///   state the daemon's primary worker is actually in every time it is asked --
    ///   the daemon keeps it alive across requests, and a project's very first
    ///   request is the one that warms it.
    ///
    /// Reporting only the first would overstate the recurring cost several-fold.
    async fn time_collection_probe(
        dir: &std::path::Path,
        expected_total: usize,
    ) -> (Duration, Duration) {
        let mut worker = crate::worker::WarmWorker::spawn(dir)
            .await
            .expect("worker should spawn");
        // `Some(vec![])` is the existing "run nothing" command the pool itself uses to
        // warm a worker: the interpreter and the `import pytest` are paid, but pytest
        // has never been invoked.
        worker.run_tests(Some(vec![])).await.unwrap();

        let started = std::time::Instant::now();
        let response = worker.collect_tests().await.unwrap();
        let first = started.elapsed();
        assert_eq!(response.error, None, "the probe must have succeeded");
        assert_eq!(
            response.collected_test_ids.map(|ids| ids.len()),
            Some(expected_total)
        );

        worker.run_tests(None).await.unwrap();
        let started = std::time::Instant::now();
        let response = worker.collect_tests().await.unwrap();
        let steady = started.elapsed();
        assert_eq!(response.error, None);

        (first, steady)
    }

    /// The timing evidence for pooling the FALLBACK path, including the cost of the
    /// live collection pass it depends on.
    ///
    /// Ignored by default: it burns real CPU. Run with
    /// `cargo test -p nitrod -- --ignored --nocapture the_pool_is_measurably_faster_on_a_fallback`.
    ///
    /// Two fixtures, because the honest answer differs:
    ///
    /// - 240 tests with real per-test work, in a package whose `__init__.py` is
    ///   edited to trigger the fallback -- the case this feature exists for.
    /// - 240 near-instant tests, same shape -- where there is nothing for extra
    ///   processes to absorb and the collection pass is pure additive cost. Measured
    ///   and printed rather than asserted as a win.
    #[tokio::test]
    #[ignore = "timing benchmark: burns real CPU, run explicitly with --ignored --nocapture"]
    async fn the_pool_is_measurably_faster_on_a_fallback_run() {
        let root = std::env::temp_dir().join(format!(
            "nitrod-server-fallback-bench-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);

        let files = 12;
        let per_file = 20;
        let total = files * per_file;
        let pooled_config = PoolConfig {
            max_workers: 8,
            min_tests_for_pool: 12,
            min_tests_per_worker: 6,
            file_atomic_split: false,
            durations: HashMap::new(),
        };
        let single_config = PoolConfig::single();

        for (label, burn) in [("real per-test work", 80_000u64), ("near-instant", 1u64)] {
            let single_dir = root.join(format!("single-{burn}"));
            let pooled_dir = root.join(format!("pooled-{burn}"));
            write_package_fixture(&single_dir, files, per_file, burn);
            write_package_fixture(&pooled_dir, files, per_file, burn);

            let (first_probe, steady_probe) = time_collection_probe(&pooled_dir, total).await;
            let single_times =
                time_fallback_runs(&single_dir, single_config.clone(), 3, total).await;
            let pooled_times =
                time_fallback_runs(&pooled_dir, pooled_config.clone(), 3, total).await;

            println!(
                "\n== {total} tests over {files} files, {label}: full-suite fallback (touch pkg/__init__.py) =="
            );
            println!(
                "live collection pass alone: {:.0}ms on a worker that has never run pytest, {:.0}ms on one that has \
                 (the daemon's primary worker is always the latter)",
                first_probe.as_secs_f64() * 1000.0,
                steady_probe.as_secs_f64() * 1000.0
            );
            for (run, (s, p)) in single_times.iter().zip(pooled_times.iter()).enumerate() {
                println!(
                    "run {}: sequential {:>7.0}ms   pooled {:>7.0}ms   speedup {:.2}x{}",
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
            let steady_single: f64 = single_times[1..].iter().map(|d| d.as_secs_f64()).sum();
            let steady_pooled: f64 = pooled_times[1..].iter().map(|d| d.as_secs_f64()).sum();
            println!(
                "steady-state speedup: {:.2}x",
                steady_single / steady_pooled
            );
        }
    }

    /// How the fallback's wall clock actually scales with pool width -- the evidence
    /// behind `crate::pool::MAX_POOL_WORKERS`.
    ///
    /// Worth measuring separately from the speedup benchmark above because the cap
    /// is the one number in `PoolConfig` that pooling the fallback path could
    /// plausibly have invalidated: it was chosen when the pool only ever ran
    /// selections, which for an agent's edit/rerun loop are usually small. A
    /// full-suite fallback is the largest batch nitro ever runs, so if the 9th
    /// through 16th worker were ever going to earn their keep, this is where it
    /// would show.
    ///
    /// Widths above the machine's core count are included deliberately: the answer
    /// that matters is whether the curve keeps improving or flattens, and it can
    /// only flatten against something.
    ///
    /// Note this builds `PoolConfig` literals, so widths above `MAX_POOL_WORKERS`
    /// are reachable HERE and nowhere else -- production goes through
    /// `PoolConfig::from_env`, which clamps. That is what makes measuring past the
    /// cap possible; it is not a way around it.
    #[tokio::test]
    #[ignore = "timing benchmark: burns real CPU, run explicitly with --ignored --nocapture"]
    async fn fallback_wall_clock_against_pool_width() {
        let root = std::env::temp_dir().join(format!(
            "nitrod-server-fallback-width-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);

        let files = 16;
        let per_file = 20;
        let total = files * per_file;

        println!("\n== {total} tests over {files} files, real per-test work: fallback wall clock by pool width ==");
        println!(
            "(this machine reports {} available cores)",
            std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(0)
        );
        let mut baseline: Option<f64> = None;
        for width in [1usize, 2, 4, 8, 10, 12, 16] {
            let dir = root.join(format!("width-{width}"));
            write_package_fixture(&dir, files, per_file, 80_000);
            let config = PoolConfig {
                max_workers: width,
                min_tests_for_pool: 12,
                min_tests_per_worker: 6,
                file_atomic_split: false,
                durations: HashMap::new(),
            };
            let times = time_fallback_runs(&dir, config.clone(), 2, total).await;
            let mean =
                times.iter().map(|d| d.as_secs_f64()).sum::<f64>() / times.len() as f64 * 1000.0;
            let base = *baseline.get_or_insert(mean);
            println!(
                "{width:>2} worker(s): {mean:>7.0}ms   {:.2}x vs one worker",
                base / mean
            );
        }
    }

    // --- the result cache: a selected test that is already known to pass on exactly
    // this content is reported, not executed ---
    //
    // Every test below proves "did it really run?" with a side effect, not with a
    // count in the summary: the fixture's test appends one byte to a counter file
    // every time its body actually executes. A summary can say "1 passed" either way;
    // only the counter distinguishes a cache hit from a run.
    //
    // The counter lives OUTSIDE the project directory on purpose. Inside it, it would
    // be an untracked file the graph has no coverage for, so every run would see an
    // unknown changed file, trip the safety fallback, and never reach the cache at
    // all -- the tests would pass while proving nothing.

    /// A project with two source modules and one test that touches both, plus a
    /// counter of its real executions.
    fn write_fixture_project_with_an_execution_counter(
        dir: &std::path::Path,
        counter: &std::path::Path,
    ) {
        fs::create_dir_all(dir).unwrap();
        fs::write(dir.join("foo.py"), "def add(a, b):\n    return a + b\n").unwrap();
        fs::write(dir.join("bar.py"), "def mul(a, b):\n    return a * b\n").unwrap();
        fs::write(
            dir.join("test_foo.py"),
            format!(
                "from foo import add\nfrom bar import mul\n\n\ndef test_math():\n    \
                 with open({counter:?}, \"a\") as handle:\n        handle.write(\"x\")\n    \
                 assert add(1, 2) == 3\n    assert mul(2, 3) == 6\n",
                counter = counter.to_string_lossy()
            ),
        )
        .unwrap();
        git_init_and_commit(dir);
    }

    /// How many times the fixture's test has really executed its body.
    fn executions(counter: &std::path::Path) -> usize {
        fs::read_to_string(counter)
            .map(|contents| contents.len())
            .unwrap_or(0)
    }

    fn expect_run_result(response: ClientResponse, label: &str) -> RunSummary {
        match response {
            ClientResponse::RunResult(summary) => summary,
            ClientResponse::Error { message } => {
                panic!("expected a RunResult for {label}, got error: {message}")
            }
        }
    }

    /// The `handle_run` wiring for targeted claims (task #174, step 3),
    /// end to end through the production entry point: a stored plain
    /// speculation serves a bare full-id targeted request as a filtered,
    /// speculative-labeled view -- and the same request shape carrying a
    /// `-k` filter never claims, because a stored run cannot reproduce
    /// pytest's match semantics.
    #[tokio::test]
    async fn a_targeted_request_is_served_from_a_stored_speculation_through_handle_run() {
        let dir = std::env::temp_dir().join(format!(
            "nitrod-targeted-claim-e2e-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        write_fixture_project_with_two_tests(&dir);
        let project_path = dir.to_string_lossy().to_string();
        let state: SharedProjectState =
            Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new()));
        let speculation = crate::watch::Speculation::default();

        // Seed the slot exactly as the watcher would: the fixture leaves a
        // pending edit to `sub`, so the speculative run executes test_sub.
        speculation.run_speculative(&dir, state.clone()).await;

        // A `-k`-carrying request must run for real, never claim. It goes
        // FIRST: a claim here would consume the slot and turn the assertion
        // below into a vacuous pass.
        let with_filter = handle_run(
            &project_path,
            None,
            RunOptions {
                targets: vec!["test_foo.py::test_sub".to_string()],
                extra_args: vec!["-k".to_string(), "sub".to_string()],
                run_all: false,
                exit_first: false,
            },
            state.clone(),
            speculation.clone(),
        )
        .await;
        let filtered = expect_run_result(with_filter, "the -k run");
        assert!(
            !filtered.speculative,
            "a -k request must never be served from a stored speculation: {filtered:?}"
        );

        let served = handle_run(
            &project_path,
            None,
            RunOptions {
                targets: vec!["test_foo.py::test_sub".to_string()],
                extra_args: vec![],
                run_all: false,
                exit_first: false,
            },
            state.clone(),
            speculation.clone(),
        )
        .await;
        let summary = expect_run_result(served, "the targeted claim");
        assert!(
            summary.speculative,
            "the stored speculation executed exactly this id on exactly this \
             tree, so the targeted request must be served from it: {summary:?}"
        );
        assert_eq!(summary.selected, 1, "{summary:?}");
        assert_eq!(summary.passed, 1, "{summary:?}");
    }

    /// THE FEATURE, end to end: an agent applies an edit, runs, reverts it, and runs
    /// again -- the trial-and-error loop this whole project exists to serve. The
    /// reverted state is byte-identical to one the test has already passed on, so the
    /// third run must NOT execute the test, and must still report it as passing.
    ///
    /// The counter is the proof. `selected: 1, passed: 1` is what a normal selective
    /// run reports too; only the counter staying at 2 shows pytest never ran the test
    /// body a third time.
    #[tokio::test]
    async fn a_reverted_edit_reports_the_known_pass_from_cache_without_executing_the_test() {
        let dir = std::env::temp_dir().join(format!(
            "nitrod-server-cache-hit-test-{}",
            std::process::id()
        ));
        let counter =
            std::env::temp_dir().join(format!("nitrod-cache-hit-counter-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_file(&counter);
        write_fixture_project_with_an_execution_counter(&dir, &counter);
        let project_path = dir.to_string_lossy().to_string();
        let state: ProjectState = Arc::new(Mutex::new(HashMap::new()));
        let timeout = std::time::Duration::from_secs(30);

        let original = fs::read_to_string(dir.join("foo.py")).unwrap();

        // Run 1: first-ever run, everything unknown, fallback, the test really runs
        // and passes -- which is what records the pass for this content.
        let first = expect_run_result(
            handle_run_with_timeout(&project_path, None, state.clone(), timeout).await,
            "run 1",
        );
        assert!(
            first.fallback_reason.is_some(),
            "the first-ever run must fall back: {first:?}"
        );
        assert_eq!(first.passed, 1);
        assert_eq!(
            first.cached, 0,
            "a fallback run must never serve anything from cache: {first:?}"
        );
        assert_eq!(
            executions(&counter),
            1,
            "the fallback run must really have executed the test"
        );

        // Run 2: the agent's edit. Selective, and the test runs for real again --
        // this content has never passed before.
        fs::write(dir.join("foo.py"), "def add(a, b):\n    return a + b + 0\n").unwrap();
        let second = expect_run_result(
            handle_run_with_timeout(&project_path, None, state.clone(), timeout).await,
            "run 2",
        );
        assert_eq!(
            second.fallback_reason, None,
            "foo.py is known, so this is the selective path: {second:?}"
        );
        assert_eq!(second.selected, 1);
        assert_eq!(
            second.cached, 0,
            "this content has never passed before, so nothing may be cached: {second:?}"
        );
        assert_eq!(
            executions(&counter),
            2,
            "run 2 must really have executed the test"
        );

        // Run 3: the agent reverts. foo.py differs from the hashes recorded at the end
        // of run 2, so the test IS selected -- but every file it depends on is now
        // byte-identical to run 1's state, which passed.
        fs::write(dir.join("foo.py"), &original).unwrap();
        let third = expect_run_result(
            handle_run_with_timeout(&project_path, None, state.clone(), timeout).await,
            "run 3",
        );

        assert_eq!(
            third.fallback_reason, None,
            "the selective path, not a fallback: {third:?}"
        );
        assert_eq!(
            third.selected, 1,
            "the reverted file still selects its test: {third:?}"
        );
        assert_eq!(
            third.passed, 1,
            "a cache-skipped test must still be reported as passing: {third:?}"
        );
        assert_eq!(third.failed, 0);
        assert_eq!(
            third.cached, 1,
            "the pass must be reported as served from cache, not as a fresh run: {third:?}"
        );
        assert_eq!(
            third.cached_test_ids,
            vec!["test_foo.py::test_math".to_string()]
        );
        assert_eq!(
            executions(&counter),
            2,
            "THE FEATURE: the test must NOT have been executed a third time -- its dependencies are \
             byte-identical to a state it already passed in"
        );
    }

    /// THE FAIL EXCLUSION. A test that failed must always run again, even once its
    /// files are reverted to content it previously passed on, and a failure must never
    /// be served from cache either. Caching a failure could report a stale failure for
    /// a test that something outside the file contents has since fixed; re-running a
    /// test that did not need it costs only time.
    #[tokio::test]
    async fn a_test_that_failed_is_always_re_executed_and_a_failure_is_never_served_from_cache() {
        let dir = std::env::temp_dir().join(format!(
            "nitrod-server-cache-fail-test-{}",
            std::process::id()
        ));
        let counter =
            std::env::temp_dir().join(format!("nitrod-cache-fail-counter-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_file(&counter);
        write_fixture_project_with_an_execution_counter(&dir, &counter);
        let project_path = dir.to_string_lossy().to_string();
        let state: ProjectState = Arc::new(Mutex::new(HashMap::new()));
        let timeout = std::time::Duration::from_secs(30);

        let good = fs::read_to_string(dir.join("foo.py")).unwrap();
        let broken = "def add(a, b):\n    return a + b + 1\n".to_string();

        // Run 1: fallback, the test really runs and passes on `good`.
        let first = expect_run_result(
            handle_run_with_timeout(&project_path, None, state.clone(), timeout).await,
            "run 1",
        );
        assert_eq!(first.passed, 1);
        assert_eq!(executions(&counter), 1);

        // Run 2: the agent breaks it. The test runs and FAILS.
        fs::write(dir.join("foo.py"), &broken).unwrap();
        let second = expect_run_result(
            handle_run_with_timeout(&project_path, None, state.clone(), timeout).await,
            "run 2",
        );
        assert_eq!(
            second.failed, 1,
            "the broken edit must make the test fail: {second:?}"
        );
        assert_eq!(second.cached, 0);
        // 2 real runs + 1 flake-quarantine retry of the failure on a fresh worker.
        assert_eq!(executions(&counter), 3);

        // Run 3: the agent reverts to `good` -- content the test DID pass on, back in
        // run 1. It must still run for real: the test's last recorded outcome is a
        // failure, and this crate resolves that uncertainty toward running.
        fs::write(dir.join("foo.py"), &good).unwrap();
        let third = expect_run_result(
            handle_run_with_timeout(&project_path, None, state.clone(), timeout).await,
            "run 3",
        );
        assert_eq!(
            third.cached, 0,
            "a test whose last outcome was a failure must never be cache-skipped: {third:?}"
        );
        assert_eq!(third.passed, 1);
        assert_eq!(
            executions(&counter),
            4,
            "the test must have really re-executed after its failure, not been served a cached pass"
        );

        // Run 4: the agent re-applies the exact same broken content it already failed
        // on. A cached failure would be reported here without running anything; there
        // is no such thing, so it runs and fails for real.
        fs::write(dir.join("foo.py"), &broken).unwrap();
        let fourth = expect_run_result(
            handle_run_with_timeout(&project_path, None, state.clone(), timeout).await,
            "run 4",
        );
        assert_eq!(
            fourth.cached, 0,
            "a failing result must never be served from cache: {fourth:?}"
        );
        assert_eq!(fourth.failed, 1);
        assert_eq!(fourth.failures[0].id, "test_foo.py::test_math");
        assert_eq!(
            executions(&counter),
            6,
            "the previously-failing content must be re-executed, not cached \
             (5th execution; the 6th is its flake-quarantine retry, which also fails)"
        );
    }

    /// The cache compares EVERY file a test depends on, not just the one that
    /// triggered selection. Here the test depends on `foo.py`, `bar.py` and its own
    /// file; a run whose only difference is `bar.py` must miss the cache and really
    /// execute, even though `foo.py` and the test file are in a state that has passed.
    #[tokio::test]
    async fn touching_any_single_dependency_invalidates_the_cached_pass() {
        let dir = std::env::temp_dir().join(format!(
            "nitrod-server-cache-dep-test-{}",
            std::process::id()
        ));
        let counter =
            std::env::temp_dir().join(format!("nitrod-cache-dep-counter-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_file(&counter);
        write_fixture_project_with_an_execution_counter(&dir, &counter);
        let project_path = dir.to_string_lossy().to_string();
        let state: ProjectState = Arc::new(Mutex::new(HashMap::new()));
        let timeout = std::time::Duration::from_secs(30);

        let original_foo = fs::read_to_string(dir.join("foo.py")).unwrap();

        // Run 1: fallback, real execution, pass recorded for (foo.py, bar.py, test_foo.py).
        expect_run_result(
            handle_run_with_timeout(&project_path, None, state.clone(), timeout).await,
            "run 1",
        );
        assert_eq!(executions(&counter), 1);

        // Run 2: edit foo.py, real execution, second passing state recorded.
        fs::write(dir.join("foo.py"), "def add(a, b):\n    return a + b + 0\n").unwrap();
        expect_run_result(
            handle_run_with_timeout(&project_path, None, state.clone(), timeout).await,
            "run 2",
        );
        assert_eq!(executions(&counter), 2);

        // Run 3: revert foo.py -- a cache hit, establishing that the cache really is
        // live in this fixture, so run 4's miss below is attributable to bar.py alone.
        fs::write(dir.join("foo.py"), &original_foo).unwrap();
        let third = expect_run_result(
            handle_run_with_timeout(&project_path, None, state.clone(), timeout).await,
            "run 3",
        );
        assert_eq!(
            third.cached, 1,
            "reverting foo.py must hit the cache: {third:?}"
        );
        assert_eq!(executions(&counter), 2);

        // Run 4: a DIFFERENT dependency moves. foo.py and test_foo.py are untouched
        // and in a state that has passed, but bar.py is not, so the recorded
        // fingerprint -- which covers all three -- cannot match.
        fs::write(dir.join("bar.py"), "def mul(a, b):\n    return a * b + 0\n").unwrap();
        let fourth = expect_run_result(
            handle_run_with_timeout(&project_path, None, state.clone(), timeout).await,
            "run 4",
        );
        assert_eq!(
            fourth.fallback_reason, None,
            "bar.py is a known file, so this is the selective path: {fourth:?}"
        );
        assert_eq!(fourth.selected, 1);
        assert_eq!(
            fourth.cached, 0,
            "a change to any single dependency must invalidate the cached pass, even when the others match: {fourth:?}"
        );
        assert_eq!(fourth.passed, 1);
        assert_eq!(
            executions(&counter),
            3,
            "the test must really have re-executed after bar.py changed"
        );
    }

    /// CONSTRAINT 3: a test pulled in by the safety-invariant fallback must never be
    /// cache-skipped, however well its own dependencies match a recorded pass. The
    /// fallback fires precisely because the graph has no coverage data for something
    /// that changed -- so the unknown file may well affect this test in a way its
    /// known dependency hashes cannot show. Skipping there would gut the one
    /// mechanism that exists for the case where confidence is absent.
    ///
    /// Constructed so that the cache WOULD hit if it were consulted: the tree is
    /// reverted to exactly the state of a recorded pass, and only then is an unknown
    /// file added.
    #[tokio::test]
    async fn a_fallback_selected_test_is_never_cache_skipped_even_when_its_dependencies_match() {
        let dir = std::env::temp_dir().join(format!(
            "nitrod-server-cache-fallback-test-{}",
            std::process::id()
        ));
        let counter = std::env::temp_dir().join(format!(
            "nitrod-cache-fallback-counter-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_file(&counter);
        write_fixture_project_with_an_execution_counter(&dir, &counter);
        let project_path = dir.to_string_lossy().to_string();
        let state: ProjectState = Arc::new(Mutex::new(HashMap::new()));
        let timeout = std::time::Duration::from_secs(30);

        let original = fs::read_to_string(dir.join("foo.py")).unwrap();

        // Runs 1 and 2 establish two recorded passing states, exactly as in the
        // cache-hit test above.
        expect_run_result(
            handle_run_with_timeout(&project_path, None, state.clone(), timeout).await,
            "run 1",
        );
        fs::write(dir.join("foo.py"), "def add(a, b):\n    return a + b + 0\n").unwrap();
        expect_run_result(
            handle_run_with_timeout(&project_path, None, state.clone(), timeout).await,
            "run 2",
        );
        assert_eq!(executions(&counter), 2);

        // Revert to run 1's state -- which on its own would be a cache hit -- and add
        // a file the graph has never seen, which is what trips the fallback.
        fs::write(dir.join("foo.py"), &original).unwrap();
        fs::write(dir.join("helpers.py"), "def helper():\n    return 42\n").unwrap();

        let third = expect_run_result(
            handle_run_with_timeout(&project_path, None, state.clone(), timeout).await,
            "run 3",
        );
        let reason = third.fallback_reason.clone().unwrap_or_else(|| {
            panic!(
                "a file with no coverage data must trip the safety-invariant fallback: {third:?}"
            )
        });
        assert!(
            reason.contains("helpers.py"),
            "the fallback must name the file that caused it: {reason}"
        );
        assert_eq!(
            third.cached, 0,
            "a fallback run must never serve a result from cache: {third:?}"
        );
        assert_eq!(
            executions(&counter),
            3,
            "the fallback must really execute the test even though its own dependencies are byte-identical \
             to a recorded pass -- the fallback exists because confidence is absent"
        );
        assert_eq!(third.passed, 1);
    }

    /// A project whose single test depends on `foo.py` AND on a flag file living
    /// outside the project directory, so the flag is invisible to nitro's content
    /// scan. That is the whole point: it makes the test's outcome change for a reason
    /// no fingerprint can see, which is exactly the situation the wipe-on-failure rule
    /// exists to handle.
    fn write_fixture_project_with_an_external_flag(
        dir: &std::path::Path,
        counter: &std::path::Path,
        flag: &std::path::Path,
    ) {
        fs::create_dir_all(dir).unwrap();
        fs::write(flag, "ok").unwrap();
        // Committed as C0, then edited below, so a `--base-ref HEAD` run has a real
        // git-visible diff to select on.
        fs::write(dir.join("foo.py"), "def add(a, b):\n    return a + b\n").unwrap();
        fs::write(
            dir.join("test_foo.py"),
            format!(
                "from foo import add\n\n\ndef test_add():\n    \
                 with open({counter:?}, \"a\") as handle:\n        handle.write(\"x\")\n    \
                 with open({flag:?}) as handle:\n        assert handle.read().strip() == \"ok\"\n    \
                 assert add(1, 2) == 3\n",
                counter = counter.to_string_lossy(),
                flag = flag.to_string_lossy()
            ),
        )
        .unwrap();
        git_init_and_commit(dir);
    }

    /// THE REGRESSION TEST for the invalidation gap found in review.
    ///
    /// Cache invalidation used to sit inside the same `if let Some(current) =
    /// &scanned_hashes` guard as the pass-recording, but only pass-recording needs the
    /// hashes. A `--base-ref` run -- reachable straight from the CLI, and what the
    /// correctness-validation harness uses -- never scans them, so a failure observed
    /// during one left every stale passing fingerprint intact. The next plain run then
    /// reported a cached PASS for a test that had failed one run earlier on
    /// byte-identical content: nitro claiming a test passes when it was just watched
    /// fail, which is precisely the failure mode this project exists to prevent.
    ///
    /// The break is deliberately made in the external flag file rather than in a source
    /// file, so the tree's content hashes are identical to a state that really did pass
    /// and the stale fingerprint genuinely matches. A break in `foo.py` would change the
    /// fingerprint and the cache would miss for the wrong reason, proving nothing.
    #[tokio::test]
    async fn a_failure_observed_on_a_base_ref_run_invalidates_the_cache_for_later_plain_runs() {
        let dir = std::env::temp_dir().join(format!(
            "nitrod-server-cache-baseref-test-{}",
            std::process::id()
        ));
        let counter = std::env::temp_dir().join(format!(
            "nitrod-cache-baseref-counter-{}",
            std::process::id()
        ));
        let flag =
            std::env::temp_dir().join(format!("nitrod-cache-baseref-flag-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_file(&counter);
        write_fixture_project_with_an_external_flag(&dir, &counter, &flag);
        let project_path = dir.to_string_lossy().to_string();
        let state: ProjectState = Arc::new(Mutex::new(HashMap::new()));
        let timeout = std::time::Duration::from_secs(30);

        // C1: an uncommitted edit, so `--base-ref HEAD` below has something to report.
        let c1 = "def add(a, b):\n    return a + b + 0\n".to_string();
        fs::write(dir.join("foo.py"), &c1).unwrap();

        // Run 1 (plain): fallback, real execution, passes -> fingerprint for the C1 tree.
        let first = expect_run_result(
            handle_run_with_timeout(&project_path, None, state.clone(), timeout).await,
            "run 1",
        );
        assert_eq!(first.passed, 1);
        assert_eq!(executions(&counter), 1);

        // Run 2 (plain): C2, real execution, passes -> a second fingerprint, and the
        // recorded baseline moves to the C2 tree.
        fs::write(
            dir.join("foo.py"),
            "def add(a, b):\n    return a + b + 0 + 0\n",
        )
        .unwrap();
        let second = expect_run_result(
            handle_run_with_timeout(&project_path, None, state.clone(), timeout).await,
            "run 2",
        );
        assert_eq!(second.passed, 1);
        assert_eq!(executions(&counter), 2);

        // Back to C1 -- a tree state whose fingerprint is cached as passing -- and break
        // the test through the one input no content hash can see.
        fs::write(dir.join("foo.py"), &c1).unwrap();
        fs::write(&flag, "broken").unwrap();

        // Run 3 (--base-ref HEAD): git reports foo.py as differing from the commit, so
        // the test is selected and really runs. It fails, for real.
        let third = expect_run_result(
            handle_run_with_timeout(&project_path, Some("HEAD"), state.clone(), timeout).await,
            "run 3 (--base-ref)",
        );
        assert_eq!(
            third.failed, 1,
            "the broken flag must make the base-ref run fail: {third:?}"
        );
        assert_eq!(
            third.cached, 0,
            "a --base-ref run never serves from cache: {third:?}"
        );
        assert_eq!(
            executions(&counter),
            4,
            "the base-ref run must really have executed the test \
             (3rd execution; the 4th is the flake-quarantine retry, which also fails)"
        );

        // Run 4 (plain): the tree is still C1, which differs from the recorded baseline
        // (C2), so the test is selected again -- and its C1 fingerprint is exactly the
        // one run 1 recorded as passing. THE BUG: before the fix, run 3's failure never
        // reached the cache, so this reported `cached: 1, passed: 1` for a test that had
        // just failed, without running it.
        let fourth = expect_run_result(
            handle_run_with_timeout(&project_path, None, state.clone(), timeout).await,
            "run 4",
        );
        assert_eq!(
            fourth.cached, 0,
            "a failure observed on ANY run path must empty that test's cache -- reporting a cached pass \
             for a test watched failing one run earlier is the exact failure this crate exists to prevent: {fourth:?}"
        );
        assert_eq!(
            executions(&counter),
            5,
            "the test must really have re-executed rather than being served from cache \
             (no quarantine retry here: run 3 already recorded it as a standing failure)"
        );
        assert_eq!(
            fourth.failed, 1,
            "and it must fail again, because it is still broken: {fourth:?}"
        );
        assert_eq!(fourth.passed, 0);
    }

    /// The second instance of the same root cause, found by code-reading during review
    /// and pinned here empirically.
    ///
    /// `nitro_worker` can report a pytest-level `error` ALONGSIDE results for tests that
    /// did produce verdicts before it gave up (pytest exit codes 2/3/4 after some tests
    /// already ran -- see `_run_tests`). `handle_run_with_timeout` returns
    /// `ClientResponse::Error` on any non-`None` error, so anything placed after that
    /// return never sees those very real failures.
    ///
    /// Driven with a fake worker because producing a genuine "error plus partial
    /// results" response from real pytest reliably is far harder than the property being
    /// tested. The assertion is made against the PERSISTED graph, not the in-memory one,
    /// because this arm returns before the run's normal save: an invalidation that never
    /// reached disk would be silently undone by the next daemon restart.
    #[tokio::test]
    async fn a_failure_reported_alongside_a_worker_error_still_invalidates_the_cache_on_disk() {
        let dir = std::env::temp_dir().join(format!(
            "nitrod-server-cache-error-test-{}",
            std::process::id()
        ));
        let counter =
            std::env::temp_dir().join(format!("nitrod-cache-error-counter-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_file(&counter);
        write_fixture_project_with_an_execution_counter(&dir, &counter);
        let project_path = dir.to_string_lossy().to_string();
        let timeout = std::time::Duration::from_secs(30);
        let test_id = "test_foo.py::test_math";

        // Run 1, real worker: the test really runs and passes, so a real fingerprint is
        // recorded and persisted.
        let first_state: ProjectState = Arc::new(Mutex::new(HashMap::new()));
        let first = expect_run_result(
            handle_run_with_timeout(&project_path, None, first_state.clone(), timeout).await,
            "run 1",
        );
        assert_eq!(first.passed, 1);

        // The precondition, asserted rather than assumed: the graph on disk really does
        // hold a cached pass for the tree as it stands.
        let scan = nitro_core::diff::scan_working_tree(&dir).unwrap().hashes;
        let saved = crate::persist::load(&dir);
        assert!(
            saved.has_cached_pass(test_id, &saved.dependency_index(), &scan),
            "the persisted graph must hold a cached pass before the failing run, or this test proves nothing"
        );

        // A worker that answers normally but reports a failing result TOGETHER with a
        // pytest-level error -- the shape `_run_tests` produces when pytest gives up
        // after some tests have already produced verdicts.
        write_fake_worker(
            &dir,
            &format!(
                "import json\nimport sys\n\nsys.stdin.readline()\n\
                 print(json.dumps({{\"results\": [{{\"id\": {test_id:?}, \"passed\": False, \
                 \"duration_ms\": 1, \"failure_detail\": \"boom\", \"executed\": True}}], \
                 \"coverage\": {{}}, \"import_coverage\": {{}}, \
                 \"error\": \"pytest exited with 2\"}}))\nsys.stdout.flush()\n"
            ),
        );

        // A fresh ProjectState so the fake worker is the one that gets spawned.
        let second_state: ProjectState = Arc::new(Mutex::new(HashMap::new()));
        match handle_run_with_timeout(&project_path, None, second_state.clone(), timeout).await {
            ClientResponse::Error { message } => {
                assert!(
                    message.contains("worker run failed"),
                    "expected the worker error to surface: {message}"
                )
            }
            ClientResponse::RunResult(r) => {
                panic!("expected an Error response for a worker-reported error: {r:?}")
            }
        }

        // The failure was real, so the cached pass must be gone -- and gone on DISK, not
        // just in the memory of a daemon that may be restarted at any moment.
        let reloaded = crate::persist::load(&dir);
        assert!(
            !reloaded.has_cached_pass(test_id, &reloaded.dependency_index(), &scan),
            "a failure reported alongside a worker error must still empty that test's cache, and the \
             wipe must be persisted -- this arm returns before the run's normal save"
        );
    }

    /// THE REGRESSION TEST for the gap POOLING opens in the invalidation rule.
    ///
    /// `apply_run_result`'s invalidation loop only sees results that reach it. A
    /// pooled run writes a command to every worker and then reads the replies in
    /// turn, so worker 1 can hand back a `WorkerResponse` containing a real, observed
    /// FAILURE and worker 2 can then die -- at which point `WorkerPool::run_tests`
    /// returns `Err` and the already-collected responses are discarded with it. The
    /// failure was genuinely observed and never reaches the invalidation loop, so
    /// without `run::invalidate_dispatched` the test's stale passing fingerprint
    /// survives; the hashes stay stale on an errored run, so the next plain run
    /// re-selects that test and serves it a cached PASS on content it was just
    /// watched fail. A single warm worker could not produce this -- one that dies
    /// delivers no results at all -- so it is new to pooling, and it is the same
    /// class of bug the unconditional invalidation was written to close.
    ///
    /// Driven with a single dead fake worker rather than a real two-worker race: the
    /// fix is uniform (any dispatched selective run whose outcomes never came back
    /// wipes them all), so the property is exactly as well pinned, and a test that
    /// depends on winning a race between two subprocesses would be flaky. The
    /// assertion is on the PERSISTED graph, because this arm evicts the project from
    /// `state` -- an in-memory wipe would be thrown away with it.
    #[tokio::test]
    async fn a_dispatched_run_that_never_reported_back_still_empties_the_cache_on_disk() {
        let dir = std::env::temp_dir().join(format!(
            "nitrod-server-cache-dispatch-lost-test-{}",
            std::process::id()
        ));
        let counter = std::env::temp_dir().join(format!(
            "nitrod-cache-dispatch-lost-counter-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_file(&counter);
        // The fake worker below has to live in the project directory (that is where
        // `python3 -m nitro_worker` looks first), but a new file there is a file the
        // graph has no coverage for, which would trip the safety fallback and make
        // run 2 a fallback rather than the SELECTIVE dispatch this test needs.
        // Gitignoring it keeps it out of the content scan entirely, and committing
        // the `.gitignore` with the fixture keeps that file itself from being the
        // unknown one.
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(".gitignore"), "nitro_worker.py\n").unwrap();
        write_fixture_project_with_an_execution_counter(&dir, &counter);
        let project_path = dir.to_string_lossy().to_string();
        let timeout = std::time::Duration::from_secs(30);
        let test_id = "test_foo.py::test_math";

        // Run 1, real worker: fallback, the test really runs and passes, so a real
        // fingerprint for this tree is recorded and persisted.
        let first_state: ProjectState = Arc::new(Mutex::new(HashMap::new()));
        let first = expect_run_result(
            handle_run_with_timeout(&project_path, None, first_state.clone(), timeout).await,
            "run 1",
        );
        assert_eq!(first.passed, 1);

        // The state whose cached pass must not survive, captured before anything
        // else moves. The precondition is asserted, not assumed.
        let passing_scan = nitro_core::diff::scan_working_tree(&dir).unwrap().hashes;
        let saved = crate::persist::load(&dir);
        assert!(
            saved.has_cached_pass(test_id, &saved.dependency_index(), &passing_scan),
            "the persisted graph must hold a cached pass before the lost run, or this test proves nothing"
        );

        // Edit a known file so run 2 is a SELECTIVE dispatch (explicit IDs) rather
        // than a fallback -- a fallback passes no IDs and stays on the primary
        // worker, where no sibling's results could be lost.
        fs::write(dir.join("foo.py"), "def add(a, b):\n    return a + b + 0\n").unwrap();

        // A worker that reads its command and dies without answering: exactly the
        // transport failure that discards whatever siblings had already returned.
        write_fake_worker(&dir, "import sys\nsys.stdin.readline()\nsys.exit(0)\n");

        let second_state: ProjectState = Arc::new(Mutex::new(HashMap::new()));
        match handle_run_with_timeout(&project_path, None, second_state.clone(), timeout).await {
            ClientResponse::Error { message } => assert!(
                message.contains("worker run failed"),
                "expected the transport failure to surface: {message}"
            ),
            ClientResponse::RunResult(r) => {
                panic!("expected an Error response for a dead worker: {r:?}")
            }
        }
        assert!(
            !second_state
                .lock()
                .await
                .contains_key(&PathBuf::from(&project_path)),
            "the pool must still be evicted -- the cache wipe must not have cost the eviction"
        );

        // Nothing about run 1's content changed, so its fingerprint would still match
        // a later run that reverted to it -- only the wipe can stop that being served
        // as a cached pass.
        let reloaded = crate::persist::load(&dir);
        assert!(
            !reloaded.has_cached_pass(test_id, &reloaded.dependency_index(), &passing_scan),
            "a dispatched run whose outcomes never came back must empty the cache for every test it \
             dispatched, and the wipe must be persisted -- this arm evicts the graph from memory"
        );
    }

    /// Two independent modules, each with its own test, each recording its own mark
    /// in the shared counter file whenever it really executes -- so a single run can
    /// be asked which of the two actually ran.
    fn write_fixture_project_with_two_counted_tests(
        dir: &std::path::Path,
        counter: &std::path::Path,
    ) {
        fs::create_dir_all(dir).unwrap();
        fs::write(dir.join("foo.py"), "def add(a, b):\n    return a + b\n").unwrap();
        fs::write(dir.join("bar.py"), "def mul(a, b):\n    return a * b\n").unwrap();
        for (test_file, module, mark, call, expected) in [
            ("test_foo.py", "foo", 'f', "add(1, 2)", 3),
            ("test_bar.py", "bar", 'b', "mul(2, 3)", 6),
        ] {
            fs::write(
                dir.join(test_file),
                format!(
                    "from {module} import *\n\n\ndef test_{module}():\n    \
                     with open({counter:?}, \"a\") as handle:\n        handle.write({mark:?})\n    \
                     assert {call} == {expected}\n",
                    counter = counter.to_string_lossy(),
                    mark = mark.to_string(),
                ),
            )
            .unwrap();
        }
        git_init_and_commit(dir);
    }

    /// How many times the test marked `mark` has really executed.
    fn executions_of(counter: &std::path::Path, mark: char) -> usize {
        fs::read_to_string(counter)
            .map(|c| c.matches(mark).count())
            .unwrap_or(0)
    }

    /// One run, both outcomes: a selection where some tests are served from cache and
    /// others really execute. This is the path a real agent session spends its time
    /// in -- reverting one thing while still working on another -- and it is the only
    /// path where the summary has to MERGE the two, rather than reporting a batch that
    /// is entirely one or entirely the other.
    ///
    /// Everything about the merged summary is asserted, because it is arithmetic that
    /// nothing else exercises: the cached test counts toward `selected` and `passed`,
    /// the executed one contributes its own real failure, and `cached_test_ids` names
    /// exactly the test that was not run.
    #[tokio::test]
    async fn a_run_can_serve_one_test_from_cache_while_really_executing_another() {
        let dir = std::env::temp_dir().join(format!(
            "nitrod-server-cache-mixed-test-{}",
            std::process::id()
        ));
        let counter =
            std::env::temp_dir().join(format!("nitrod-cache-mixed-counter-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_file(&counter);
        write_fixture_project_with_two_counted_tests(&dir, &counter);
        let project_path = dir.to_string_lossy().to_string();
        let state: ProjectState = Arc::new(Mutex::new(HashMap::new()));
        let timeout = std::time::Duration::from_secs(30);

        let original_foo = fs::read_to_string(dir.join("foo.py")).unwrap();

        // Run 1: fallback, both tests really run and pass.
        let first = expect_run_result(
            handle_run_with_timeout(&project_path, None, state.clone(), timeout).await,
            "run 1",
        );
        assert_eq!(
            first.passed, 2,
            "the fallback run must run both tests: {first:?}"
        );
        assert_eq!(
            (executions_of(&counter, 'f'), executions_of(&counter, 'b')),
            (1, 1)
        );

        // Run 2: edit foo.py. Only foo's test is selected, and it really runs --
        // giving foo's test a second recorded passing state.
        fs::write(dir.join("foo.py"), "def add(a, b):\n    return a + b + 0\n").unwrap();
        let second = expect_run_result(
            handle_run_with_timeout(&project_path, None, state.clone(), timeout).await,
            "run 2",
        );
        assert_eq!(second.selected, 1);
        assert_eq!(
            (executions_of(&counter, 'f'), executions_of(&counter, 'b')),
            (2, 1)
        );

        // Run 3: revert foo.py to the state run 1 passed on, and independently break
        // bar.py. Both files changed since run 2, so BOTH tests are selected -- but
        // only bar's test has anything new to learn.
        fs::write(dir.join("foo.py"), &original_foo).unwrap();
        fs::write(dir.join("bar.py"), "def mul(a, b):\n    return a * b + 1\n").unwrap();

        let third = expect_run_result(
            handle_run_with_timeout(&project_path, None, state.clone(), timeout).await,
            "run 3",
        );
        assert_eq!(
            third.fallback_reason, None,
            "both files are known, so this is the selective path: {third:?}"
        );
        assert_eq!(
            third.selected, 2,
            "both tests were selected; the cached one still counts as selected: {third:?}"
        );
        assert_eq!(
            third.cached, 1,
            "exactly one of the two must be served from cache: {third:?}"
        );
        assert_eq!(
            third.cached_test_ids,
            vec!["test_foo.py::test_foo".to_string()]
        );
        assert_eq!(
            third.passed, 1,
            "the cached pass must be counted as a pass in the merged summary: {third:?}"
        );
        assert_eq!(third.failed, 1);
        assert_eq!(third.failures.len(), 1);
        assert_eq!(third.failures[0].id, "test_bar.py::test_bar");
        assert_eq!(
            (executions_of(&counter, 'f'), executions_of(&counter, 'b')),
            (2, 3),
            "foo's test must not have been executed a third time, and bar's must really have run \
             (twice on this run: the real failure plus its flake-quarantine retry, which also fails)"
        );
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

    /// END TO END, through the real Python worker and the real graph: the exact
    /// edit the benchmark harness makes on every one of its twenty invocations.
    ///
    /// This is the whole pipeline the region-level fix touches -- coverage.py's
    /// per-test line numbers, the worker protocol carrying them, the working-tree
    /// scan's block structure, the graph's recorded regions, and selection -- with
    /// nothing stubbed. The unit tests in `nitro-core` prove the rule; this proves
    /// the wiring, which is where a fix like this usually fails silently (line
    /// numbers reported against one content and resolved against another, regions
    /// recorded but never read, a path-space mismatch between coverage keys and
    /// scanned keys).
    #[tokio::test]
    async fn appending_a_comment_selects_nothing_while_a_real_edit_still_selects() {
        let dir = std::env::temp_dir().join(format!(
            "nitrod-server-region-selection-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        write_fixture_project_with_two_independent_modules(&dir);
        let project_path = dir.to_string_lossy().to_string();

        let state: ProjectState = Arc::new(Mutex::new(HashMap::new()));
        let timeout = std::time::Duration::from_secs(30);

        // Run 1 seeds coverage -- including, now, which regions of foo.py
        // test_add depends on.
        match handle_run_with_timeout(&project_path, None, state.clone(), timeout).await {
            ClientResponse::RunResult(r) => assert_eq!(r.passed, 2, "{r:?}"),
            ClientResponse::Error { message: e } => panic!("run 1: {e}"),
        }

        // Run 2: the benchmark's edit, verbatim. foo.py is a known file whose
        // content really did change, so this takes the selective path -- and
        // selects nothing, because the appended line is not in any region any test
        // depends on. Before this fix the same run selected test_add.
        let mut touched = fs::read_to_string(dir.join("foo.py")).unwrap();
        touched.push_str("\n# nitro-bench-touch-3\n");
        fs::write(dir.join("foo.py"), &touched).unwrap();
        match handle_run_with_timeout(&project_path, None, state.clone(), timeout).await {
            ClientResponse::RunResult(r) => {
                assert_eq!(
                    r.fallback_reason, None,
                    "must stay on the selective path: {r:?}"
                );
                assert_eq!(
                    r.selected, 0,
                    "an appended comment reaches nothing test_add depends on: {r:?}"
                );
            }
            ClientResponse::Error { message: e } => panic!("run 2: {e}"),
        }

        // Run 3: a real change to the function test_add executes, on top of the
        // comment. The test must run, and must fail, which is what proves it
        // really executed rather than being reported from anywhere.
        fs::write(
            dir.join("foo.py"),
            "def add(a, b):\n    return a + b + 1\n\n# nitro-bench-touch-3\n",
        )
        .unwrap();
        match handle_run_with_timeout(&project_path, None, state.clone(), timeout).await {
            ClientResponse::RunResult(r) => {
                assert_eq!(r.fallback_reason, None, "{r:?}");
                assert_eq!(r.selected, 1, "the edited function's test must run: {r:?}");
                assert_eq!(r.failed, 1, "and must really have executed: {r:?}");
                assert_eq!(r.failures[0].id, "test_foo.py::test_add");
            }
            ClientResponse::Error { message: e } => panic!("run 3: {e}"),
        }
    }
}

#[cfg(test)]
mod flake_quarantine_tests {
    use super::*;
    use std::fs;
    use std::sync::Arc;
    use tokio::sync::Mutex;

    /// End to end through the real daemon path: a test that fails on its
    /// first execution in any given process and passes on the next (leaked
    /// module state, the #133 shape -- modeled with an on-disk sentinel so it
    /// spans processes deterministically) comes back as a labeled FLAKY pass,
    /// not a failure. A genuinely failing test (fails every time, anywhere)
    /// stays a failure -- the quarantine must never launder real breakage.
    #[tokio::test]
    async fn a_first_run_only_failure_is_quarantined_as_flaky_and_a_real_failure_is_not() {
        let dir = std::env::temp_dir().join(format!(
            "nitrod-flake-quarantine-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("test_mixed.py"),
            r#"
import os

def test_flaky_until_retried():
    # Fails the FIRST time it runs after the sentinel is cleared, passes on
    # every later attempt -- including the quarantine's fresh-process retry.
    if not os.path.exists("sentinel.txt"):
        with open("sentinel.txt", "w") as f:
            f.write("seen")
        assert False, "first-attempt failure (leaked-state shape)"
    assert True

def test_genuinely_broken():
    assert 1 == 2
"#,
        )
        .unwrap();
        for args in [
            vec!["init", "-q"],
            vec!["config", "user.email", "t@t.com"],
            vec!["config", "user.name", "t"],
            vec!["add", "."],
            vec!["commit", "-q", "-m", "init"],
        ] {
            std::process::Command::new("git")
                .args(&args)
                .current_dir(&dir)
                .status()
                .unwrap();
        }

        let state: ProjectState = Arc::new(Mutex::new(HashMap::new()));
        let response = handle_run_with_timeout(
            &dir.to_string_lossy(),
            None,
            state,
            std::time::Duration::from_secs(60),
        )
        .await;
        let summary = match response {
            ClientResponse::RunResult(s) => s,
            ClientResponse::Error { message } => panic!("run errored: {message}"),
        };
        assert_eq!(
            summary.flaky_test_ids,
            vec!["test_mixed.py::test_flaky_until_retried".to_string()],
            "{summary:?}"
        );
        assert_eq!(
            summary.failed, 1,
            "only the real failure remains: {summary:?}"
        );
        assert_eq!(
            summary.failures[0].id, "test_mixed.py::test_genuinely_broken",
            "{summary:?}"
        );
        assert_eq!(
            summary.passed, 1,
            "the flaky pass counts as a pass: {summary:?}"
        );
    }
}

#[cfg(test)]
mod failure_attribution_tests {
    use super::*;
    use std::fs;
    use std::sync::Arc;
    use tokio::sync::Mutex;

    /// End to end through the real daemon path, real worker, real coverage:
    /// the two answers `attribute_failures` (see `run.rs`) exists to give.
    ///
    /// Run 1 records a green baseline. Run 2 breaks ONE function's body; its
    /// test's failure must name exactly that function -- `foo.py::add` -- and
    /// must not be marked previously-failing. Run 3 changes nothing; the same
    /// failure is re-selected as standing business and must now carry
    /// `previously_failing` with NO suspects, because pinning the still-broken
    /// state on "the change since last run" (there is none) would be the exact
    /// misdirection the flag exists to prevent.
    #[tokio::test]
    async fn a_new_failure_names_the_edited_function_and_a_standing_one_says_so() {
        let dir = std::env::temp_dir().join(format!(
            "nitrod-failure-attribution-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let good = "def add(a, b):\n    return a + b\n\n\ndef mul(a, b):\n    return a * b\n";
        fs::write(dir.join("foo.py"), good).unwrap();
        fs::write(
            dir.join("test_foo.py"),
            "import foo\n\n\ndef test_add():\n    assert foo.add(1, 2) == 3\n\n\ndef test_mul():\n    assert foo.mul(2, 3) == 6\n",
        )
        .unwrap();
        for args in [
            vec!["init", "-q"],
            vec!["config", "user.email", "t@t.com"],
            vec!["config", "user.name", "t"],
            vec!["add", "."],
            vec!["commit", "-q", "-m", "init"],
        ] {
            std::process::Command::new("git")
                .args(&args)
                .current_dir(&dir)
                .status()
                .unwrap();
        }
        let state: ProjectState = Arc::new(Mutex::new(HashMap::new()));
        let timeout = std::time::Duration::from_secs(60);
        let run = |state: ProjectState| {
            let path = dir.to_string_lossy().to_string();
            let project = dir.clone();
            async move {
                let mut response =
                    handle_run_with_timeout(&path, None, state.clone(), timeout).await;
                // This test asserts CLIENT-facing labels (`previously_failing`
                // now means "this failure was already shown to you"), so each
                // response passes through the same boundary step `handle_run`
                // applies to everything a client receives.
                finalize_client_response(&project, &state, &mut response).await;
                response
            }
        };
        let expect = |response: ClientResponse, label: &str| match response {
            ClientResponse::RunResult(s) => s,
            ClientResponse::Error { message } => panic!("{label} errored: {message}"),
        };

        let first = expect(run(state.clone()).await, "run 1");
        assert_eq!(first.passed, 2, "green baseline: {first:?}");

        // Break `add`'s body only -- header untouched, `mul` untouched.
        fs::write(
            dir.join("foo.py"),
            good.replace("return a + b", "return a + b + 1"),
        )
        .unwrap();
        let second = expect(run(state.clone()).await, "run 2");
        assert_eq!(second.failed, 1, "{second:?}");
        let failure = &second.failures[0];
        assert_eq!(failure.id, "test_foo.py::test_add");
        assert!(
            !failure.previously_failing,
            "this failure is NEW: {failure:?}"
        );
        assert_eq!(
            failure.suspect_changes,
            vec!["foo.py::add".to_string()],
            "the edited function the failing test executed must be named, and \
             nothing else: {failure:?}"
        );

        // No edit at all: the standing failure runs again and must say it was
        // already failing rather than blame a nonexistent change.
        let third = expect(run(state.clone()).await, "run 3");
        assert_eq!(third.failed, 1, "{third:?}");
        let failure = &third.failures[0];
        assert_eq!(failure.id, "test_foo.py::test_add");
        assert!(failure.previously_failing, "{failure:?}");
        assert!(
            failure.suspect_changes.is_empty(),
            "no change happened, so nothing may be blamed: {failure:?}"
        );
    }
}

#[cfg(test)]
mod vitest_worker_tests {
    use super::*;
    use std::fs;
    use std::sync::Arc;
    use tokio::sync::Mutex;

    /// The vitest worker end to end through the real daemon path: fallback
    /// baseline, precise selection on a one-module edit, a real failure
    /// detected on the WARM instance (the stale-transform trap -- see the
    /// worker's `invalidateTransformCaches`), attribution naming the edited
    /// file, and recovery.
    ///
    /// Ignored by default: it needs node on PATH and an `npm install` of
    /// vitest into the fixture (network, or a warm npm cache). Run with
    /// `cargo test -p nitrod vitest_worker -- --ignored` where that holds.
    #[tokio::test]
    #[ignore = "needs node + npm-installable vitest; run with -- --ignored"]
    async fn the_vitest_worker_selects_precisely_and_detects_a_warm_break() {
        let dir =
            std::env::temp_dir().join(format!("nitrod-vitest-worker-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::write(
            dir.join("package.json"),
            r#"{ "name": "fixture", "private": true, "type": "module", "devDependencies": { "vitest": "^4.1.10" } }"#,
        )
        .unwrap();
        let good = "export function add(a, b) {\n  return a + b;\n}\n";
        fs::write(dir.join("src/math.js"), good).unwrap();
        fs::write(
            dir.join("src/util.js"),
            "export function shout(s) {\n  return s.toUpperCase();\n}\n",
        )
        .unwrap();
        fs::write(
            dir.join("math.test.js"),
            "import { expect, test } from \"vitest\";\nimport { add } from \"./src/math.js\";\n\ntest(\"adds\", () => {\n  expect(add(1, 2)).toBe(3);\n});\n",
        )
        .unwrap();
        fs::write(
            dir.join("util.test.js"),
            "import { expect, test } from \"vitest\";\nimport { shout } from \"./src/util.js\";\n\ntest(\"shouts\", () => {\n  expect(shout(\"hi\")).toBe(\"HI\");\n});\n",
        )
        .unwrap();
        fs::write(dir.join(".gitignore"), "node_modules/\n").unwrap();
        let npm = std::process::Command::new("npm")
            .args([
                "install",
                "--prefer-offline",
                "--no-audit",
                "--no-fund",
                "--silent",
            ])
            .current_dir(&dir)
            .status()
            .expect("npm should run");
        assert!(npm.success(), "npm install must succeed");
        for args in [
            vec!["init", "-q"],
            vec!["config", "user.email", "t@t.com"],
            vec!["config", "user.name", "t"],
            vec!["add", "."],
            vec!["commit", "-q", "-m", "init"],
        ] {
            std::process::Command::new("git")
                .args(&args)
                .current_dir(&dir)
                .status()
                .unwrap();
        }

        let state: ProjectState = Arc::new(Mutex::new(HashMap::new()));
        let timeout = std::time::Duration::from_secs(120);
        let run = |state: ProjectState| {
            let path = dir.to_string_lossy().to_string();
            async move { handle_run_with_timeout(&path, None, state, timeout).await }
        };
        let expect_summary = |response: ClientResponse, label: &str| match response {
            ClientResponse::RunResult(s) => s,
            ClientResponse::Error { message } => panic!("{label} errored: {message}"),
        };

        let first = expect_summary(run(state.clone()).await, "baseline");
        assert_eq!(first.passed, 2, "{first:?}");

        // One module's body edited: exactly its test file selected, and the
        // warm vitest instance must see the NEW content (the false negative
        // this test exists to keep dead was a pass reported here).
        fs::write(dir.join("src/math.js"), good.replace("a + b", "a + b + 1")).unwrap();
        let second = expect_summary(run(state.clone()).await, "break");
        assert_eq!(
            second.selected, 1,
            "only the edited module's test file: {second:?}"
        );
        assert_eq!(second.failed, 1, "{second:?}");
        assert_eq!(second.failures[0].id, "math.test.js");
        assert_eq!(
            second.failures[0].suspect_changes,
            vec!["src/math.js".to_string()],
            "{second:?}"
        );

        fs::write(dir.join("src/math.js"), good).unwrap();
        let third = expect_summary(run(state.clone()).await, "fix");
        assert_eq!(third.failed, 0, "{third:?}");
        assert_eq!(third.passed, 1, "{third:?}");
    }
}

#[cfg(test)]
mod new_test_detection_tests {
    use super::*;
    use std::fs;
    use std::sync::Arc;
    use tokio::sync::Mutex;

    /// Task #139, pinned end to end: an agent appends a NEW test -- very
    /// possibly the failing reproduction it just wrote -- to a test file the
    /// graph already knows. Selection works by id and cannot name a test it
    /// has never seen; before the widen pass in `run::select`, the run
    /// reported green while the new test never executed. The worst signal
    /// nitro can emit.
    #[tokio::test]
    async fn a_test_added_to_a_known_file_runs_on_the_very_next_invocation() {
        let dir =
            std::env::temp_dir().join(format!("nitrod-new-test-detection-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("foo.py"), "def add(a, b):\n    return a + b\n").unwrap();
        fs::write(
            dir.join("test_foo.py"),
            "from foo import add\n\n\ndef test_add():\n    assert add(1, 2) == 3\n",
        )
        .unwrap();
        for args in [
            vec!["init", "-q"],
            vec!["config", "user.email", "t@t.com"],
            vec!["config", "user.name", "t"],
            vec!["add", "."],
            vec!["commit", "-q", "-m", "init"],
        ] {
            std::process::Command::new("git")
                .args(&args)
                .current_dir(&dir)
                .status()
                .unwrap();
        }
        let state: ProjectState = Arc::new(Mutex::new(HashMap::new()));
        let timeout = std::time::Duration::from_secs(60);
        let run = |state: ProjectState| {
            let path = dir.to_string_lossy().to_string();
            async move { handle_run_with_timeout(&path, None, state, timeout).await }
        };
        let summary = |response: ClientResponse, label: &str| match response {
            ClientResponse::RunResult(s) => s,
            ClientResponse::Error { message } => panic!("{label} errored: {message}"),
        };

        let first = summary(run(state.clone()).await, "baseline");
        assert_eq!(first.passed, 1, "{first:?}");

        // The agent writes a brand-new FAILING test into the known file.
        let mut content = fs::read_to_string(dir.join("test_foo.py")).unwrap();
        content.push_str("\n\ndef test_new_reproduction():\n    assert add(1, 1) == 3\n");
        fs::write(dir.join("test_foo.py"), content).unwrap();

        let second = summary(run(state.clone()).await, "after new test");
        assert_eq!(
            second.failed, 1,
            "the never-before-seen test MUST run and fail: {second:?}"
        );
        assert_eq!(second.failures[0].id, "test_foo.py::test_new_reproduction");

        // And once it is known, ordinary selection takes back over: fixing
        // the assertion reselects it by id and it passes.
        let fixed = fs::read_to_string(dir.join("test_foo.py"))
            .unwrap()
            .replace("add(1, 1) == 3", "add(1, 2) == 3");
        fs::write(dir.join("test_foo.py"), fixed).unwrap();
        let third = summary(run(state.clone()).await, "after fix");
        assert_eq!(third.failed, 0, "{third:?}");
    }
}

#[cfg(test)]
mod targeted_and_all_run_tests {
    use super::*;
    use nitro_core::protocol::RunSummary;
    use std::fs;
    use std::sync::Arc;
    use tokio::sync::Mutex;

    fn fixture(name: &str, files: &[(&str, &str)]) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("nitrod-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        for (file, content) in files {
            fs::write(dir.join(file), content).unwrap();
        }
        for args in [
            vec!["init", "-q"],
            vec!["config", "user.email", "t@t.com"],
            vec!["config", "user.name", "t"],
            vec!["add", "."],
            vec!["commit", "-q", "-m", "init"],
        ] {
            std::process::Command::new("git")
                .args(&args)
                .current_dir(&dir)
                .status()
                .unwrap();
        }
        dir
    }

    fn summary(response: ClientResponse, label: &str) -> RunSummary {
        match response {
            ClientResponse::RunResult(s) => s,
            ClientResponse::Error { message } => panic!("{label} errored: {message}"),
        }
    }

    async fn run_with(
        dir: &std::path::Path,
        state: &ProjectState,
        options: RunOptions,
    ) -> ClientResponse {
        handle_run_with_options(
            &dir.to_string_lossy(),
            None,
            options,
            state.clone(),
            std::time::Duration::from_secs(60),
            PoolConfig::from_env(),
        )
        .await
    }

    /// THE safety hinge of target passthrough, end to end: a targeted run
    /// must not advance the change baseline, or the next plain run would
    /// treat the edit as already-reacted-to and permanently skip the
    /// impacted tests the targeted run didn't cover -- a broken test
    /// silently shipping on nitro's word.
    #[tokio::test]
    async fn a_targeted_run_does_not_advance_the_baseline() {
        let dir = fixture(
            "targeted-baseline",
            &[
                (
                    "lib.py",
                    "def add(a, b):\n    return a + b\n\n\ndef mul(a, b):\n    return a * b\n",
                ),
                (
                    "test_add.py",
                    "from lib import add\n\n\ndef test_add():\n    assert add(1, 2) == 3\n",
                ),
                (
                    "test_mul.py",
                    "from lib import mul\n\n\ndef test_mul():\n    assert mul(2, 3) == 6\n",
                ),
            ],
        );
        let state: ProjectState = Arc::new(Mutex::new(HashMap::new()));

        let first = summary(
            run_with(&dir, &state, RunOptions::default()).await,
            "baseline",
        );
        assert_eq!(first.passed, 2, "{first:?}");

        // The agent BREAKS mul, then does what the behavior study says agents
        // do: a targeted first run of the file they're focused on -- which is
        // the other one.
        let broken = fs::read_to_string(dir.join("lib.py"))
            .unwrap()
            .replace("return a * b", "return a * b + 1");
        fs::write(dir.join("lib.py"), broken).unwrap();

        let targeted = summary(
            run_with(
                &dir,
                &state,
                RunOptions {
                    targets: vec!["test_add.py".to_string()],
                    ..Default::default()
                },
            )
            .await,
            "targeted",
        );
        assert_eq!(targeted.failed, 0, "{targeted:?}");
        assert_eq!(
            targeted.selected, 1,
            "a targeted run runs the target and nothing else: {targeted:?}"
        );

        // The plain run after it MUST still see lib.py as changed and run the
        // impacted test the targeted run skipped -- catching the break.
        let plain = summary(
            run_with(&dir, &state, RunOptions::default()).await,
            "plain after targeted",
        );
        assert_eq!(
            plain.failed, 1,
            "the baseline must not have advanced -- test_mul must run and fail: {plain:?}"
        );
        assert_eq!(plain.failures[0].id, "test_mul.py::test_mul");
        assert_eq!(
            plain.changed_files,
            vec!["lib.py".to_string()],
            "a selective run explains itself with the changed files that drove it: {plain:?}"
        );
    }

    /// The speed half of the same hinge: what a targeted run PASSED is not
    /// paid for twice. The plain run after it either drops the test from
    /// selection outright (its per-test region records were legitimately
    /// refreshed by the run that executed it -- each refreshed record is
    /// evidence THAT test ran on exactly this content) or serves it from the
    /// pass cache. Both are "zero re-executions"; which one happens depends
    /// on whether region granularity could absorb the edit.
    #[tokio::test]
    async fn a_targeted_pass_is_not_reexecuted_by_the_next_plain_run() {
        let dir = fixture(
            "targeted-cache",
            &[
                ("lib.py", "def add(a, b):\n    return a + b\n"),
                (
                    "test_add.py",
                    "from lib import add\n\n\ndef test_add():\n    assert add(1, 2) == 3\n",
                ),
            ],
        );
        let state: ProjectState = Arc::new(Mutex::new(HashMap::new()));

        let first = summary(
            run_with(&dir, &state, RunOptions::default()).await,
            "baseline",
        );
        assert_eq!(first.passed, 1, "{first:?}");

        // A harmless edit to add's body, then a targeted run of its test.
        let edited = fs::read_to_string(dir.join("lib.py"))
            .unwrap()
            .replace("return a + b", "return b + a");
        fs::write(dir.join("lib.py"), edited).unwrap();
        let targeted = summary(
            run_with(
                &dir,
                &state,
                RunOptions {
                    targets: vec!["test_add.py".to_string()],
                    ..Default::default()
                },
            )
            .await,
            "targeted",
        );
        assert_eq!(targeted.passed, 1, "{targeted:?}");
        assert_eq!(targeted.cached, 0, "{targeted:?}");

        // The plain run must not pay for test_add again: either it fell out
        // of selection (its refreshed region records match the current
        // content it just ran on) or it was served from the pass cache. What
        // it must never be is a fresh execution -- or, worse, a failure.
        let plain = summary(
            run_with(&dir, &state, RunOptions::default()).await,
            "plain after targeted",
        );
        assert_eq!(plain.failed, 0, "{plain:?}");
        let executed = plain.selected - plain.cached;
        assert_eq!(
            executed, 0,
            "the targeted run already verified this content -- nothing should \
             execute again: {plain:?}"
        );
    }

    /// `-k` reaches pytest: only the matching subset of the targeted file runs.
    #[tokio::test]
    async fn a_k_expression_filters_within_the_targets() {
        let dir = fixture(
            "targeted-k",
            &[(
                "test_filter.py",
                "def test_alpha():\n    assert True\n\n\ndef test_beta():\n    assert True\n",
            )],
        );
        let state: ProjectState = Arc::new(Mutex::new(HashMap::new()));
        let filtered = summary(
            run_with(
                &dir,
                &state,
                RunOptions {
                    targets: vec!["test_filter.py".to_string()],
                    extra_args: vec!["-k".to_string(), "alpha".to_string()],
                    ..Default::default()
                },
            )
            .await,
            "-k run",
        );
        assert_eq!(filtered.selected, 1, "{filtered:?}");
        assert_eq!(filtered.passed, 1, "{filtered:?}");
    }

    /// A typo'd target must be named in the response, not silently absorbed
    /// by the stale-ID self-heal into a clean-looking "0 selected".
    #[tokio::test]
    async fn a_missing_target_is_reported() {
        let dir = fixture(
            "targeted-missing",
            &[("test_real.py", "def test_real():\n    assert True\n")],
        );
        let state: ProjectState = Arc::new(Mutex::new(HashMap::new()));
        let s = summary(
            run_with(
                &dir,
                &state,
                RunOptions {
                    targets: vec![
                        "test_real.py".to_string(),
                        "test_nonexistant.py".to_string(),
                    ],
                    ..Default::default()
                },
            )
            .await,
            "missing target",
        );
        assert_eq!(
            s.missing_targets,
            vec!["test_nonexistant.py".to_string()],
            "{s:?}"
        );
        assert_eq!(s.passed, 1, "the real target still ran: {s:?}");
    }

    /// `-x` is an execution modifier, not a targeting switch: selection still
    /// decides WHAT runs (review finding: bare `nitro run -x` used to bypass
    /// selection and run the whole suite), and an early stop must hold the
    /// baseline back so the tests pytest never reached stay selected.
    #[tokio::test]
    async fn exit_first_keeps_selection_and_holds_the_baseline_on_early_stop() {
        let dir = fixture(
            "exit-first",
            &[
                (
                    "lib.py",
                    "def alpha(a):\n    return a + 1\n\n\ndef omega(a):\n    return a * 2\n",
                ),
                (
                    "test_aaa.py",
                    "from lib import alpha\n\n\ndef test_alpha():\n    assert alpha(1) == 2\n",
                ),
                (
                    "test_zzz.py",
                    "from lib import omega\n\n\ndef test_omega():\n    assert omega(2) == 4\n",
                ),
                ("test_other.py", "def test_unrelated():\n    assert True\n"),
            ],
        );
        let state: ProjectState = Arc::new(Mutex::new(HashMap::new()));
        let x_opts = || RunOptions {
            exit_first: true,
            ..Default::default()
        };

        let first = summary(
            run_with(&dir, &state, RunOptions::default()).await,
            "baseline",
        );
        assert_eq!(first.passed, 3, "{first:?}");

        // Break alpha AND touch omega: both lib tests are impacted, the
        // unrelated one is not. `-x` must run the SELECTION (2 tests max),
        // not the whole suite, and must stop at the alpha failure.
        fs::write(
            dir.join("lib.py"),
            "def alpha(a):\n    return a + 2\n\n\ndef omega(a):\n    return int(a) * 2\n",
        )
        .unwrap();
        let stopped = summary(run_with(&dir, &state, x_opts()).await, "-x early stop");
        assert_eq!(stopped.failed, 1, "{stopped:?}");
        assert!(
            stopped.selected < 3,
            "-x must not have bypassed selection into a full-suite run: {stopped:?}"
        );

        // pytest may run the two selected tests in either order, and -x stops
        // at the first failure -- so either omega already ran (and passed)
        // before alpha's failure stopped the run, or it never ran and the
        // held-back baseline must make the next plain run execute it. What
        // must NEVER happen is the third combination: omega unexecuted in
        // both runs (dumped graph evidence from the flaky version of this
        // test confirmed both orders occur in practice).
        let omega_ran_under_x = stopped.passed >= 1;
        let plain = summary(
            run_with(&dir, &state, RunOptions::default()).await,
            "plain after -x",
        );
        assert_eq!(plain.failed, 1, "only alpha is genuinely broken: {plain:?}");
        if !omega_ran_under_x {
            let executed_beyond_standing = plain.selected
                > plain
                    .failures
                    .iter()
                    .filter(|f| f.previously_failing)
                    .count()
                    + plain.cached;
            assert!(
                executed_beyond_standing,
                "omega got no verdict under -x, so the baseline must not have \
                 advanced past the early stop -- the plain run has to execute it: {plain:?}"
            );
        }

        // Fix alpha; a clean `-x` run did not stop early, so it MAY advance
        // the baseline: the plain run after it selects nothing new.
        fs::write(
            dir.join("lib.py"),
            "def alpha(a):\n    return a + 1\n\n\ndef omega(a):\n    return int(a) * 2\n",
        )
        .unwrap();
        let clean_x = summary(run_with(&dir, &state, x_opts()).await, "clean -x");
        assert_eq!(clean_x.failed, 0, "{clean_x:?}");
        let after = summary(
            run_with(&dir, &state, RunOptions::default()).await,
            "plain after clean -x",
        );
        assert_eq!(
            after.selected - after.cached,
            0,
            "a clean -x run reacted to the whole selection and may advance: {after:?}"
        );
    }

    /// `nitro run --all`: full suite regardless of the (empty) diff, and each
    /// clean confirmation increments the trust ledger.
    #[tokio::test]
    async fn run_all_forces_a_full_run_and_scores_the_trust_ledger() {
        let dir = fixture(
            "run-all-ledger",
            &[
                ("lib.py", "def add(a, b):\n    return a + b\n"),
                (
                    "test_add.py",
                    "from lib import add\n\n\ndef test_add():\n    assert add(1, 2) == 3\n",
                ),
            ],
        );
        let state: ProjectState = Arc::new(Mutex::new(HashMap::new()));
        let all_opts = || RunOptions {
            run_all: true,
            ..Default::default()
        };

        let first = summary(run_with(&dir, &state, all_opts()).await, "first --all");
        assert_eq!(first.passed, 1, "{first:?}");
        assert!(
            first
                .fallback_reason
                .as_deref()
                .is_some_and(|r| r.contains("--all")),
            "{first:?}"
        );
        assert_eq!(first.verified_full_runs, Some(1), "{first:?}");

        // Unchanged tree, another --all: still a real full run (never "0
        // selected"), and the ledger advances.
        let second = summary(run_with(&dir, &state, all_opts()).await, "second --all");
        assert_eq!(second.passed, 1, "{second:?}");
        assert_eq!(second.verified_full_runs, Some(2), "{second:?}");

        // A NEW failure blocks the increment. The edit touches the test file
        // itself, so plain selection would have caught it -- no alarm.
        let broken = fs::read_to_string(dir.join("test_add.py"))
            .unwrap()
            .replace("== 3", "== 4");
        fs::write(dir.join("test_add.py"), broken).unwrap();
        let third = summary(run_with(&dir, &state, all_opts()).await, "failing --all");
        assert_eq!(third.failed, 1, "{third:?}");
        assert_eq!(
            third.verified_full_runs,
            Some(2),
            "a full run with a new failure must not count as verification: {third:?}"
        );
        assert!(third.selection_alarm.is_none(), "{third:?}");
    }
}
