//! Speculative pre-running: the daemon watches the project tree and runs the
//! impacted selection the moment a file is saved, so by the time the agent
//! invokes `nitro run` the answer usually already exists.
//!
//! Why this is safe to serve: a speculative result is stored with a
//! FINGERPRINT of the exact tree it ran against (BLAKE3 over every scanned
//! file's path and content hash, sorted). A request claims it only when the
//! tree it scanned fingerprints identically -- the same standard of evidence
//! the graph itself uses for change detection, so a claimed result is
//! byte-for-byte the run the request would have produced. Any mismatch (an
//! edit after the speculation started, an artifact the run itself wrote) is a
//! cache miss and the request runs normally, which is exactly today's
//! behavior. A wrong SERVE is structurally impossible; the failure mode of
//! this whole feature is only ever wasted background work.
//!
//! Claiming is single-shot. Today, a second `nitro run` with no edit in
//! between reports "0 selected" (the diff was consumed by the first run);
//! a speculative result claimed twice would instead replay the first answer
//! forever. Removing it on claim keeps the second request's behavior
//! identical to a world without speculation.
//!
//! The in-flight marker closes the racy window: a request that arrives while
//! the speculative run is still executing must not fall through and run
//! normally, because the speculative run will consume the very diff the
//! request came to test -- the request would then see "no changes" and report
//! 0 selected, silently hiding failures the speculation just found. Instead
//! the request awaits the in-flight run's completion and claims its result.
//!
//! `NITRO_WATCH=off` disables the watcher entirely.

use notify::{RecursiveMode, Watcher};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{watch as tokio_watch, Mutex};

use nitro_core::protocol::ClientResponse;

/// One project's speculative slot.
pub enum Slot {
    /// A speculative run is executing; subscribe to be woken when it stores.
    InFlight(tokio_watch::Receiver<bool>),
    /// An unclaimed result and the fingerprint of the tree it ran against.
    /// Boxed: a `ClientResponse` is a couple hundred bytes of `RunSummary`
    /// while `InFlight` is a 16-byte receiver, and this enum is stored per
    /// project in a long-lived map (clippy: large_enum_variant).
    Done {
        fingerprint: String,
        response: Box<ClientResponse>,
    },
}

#[derive(Clone, Default)]
pub struct Speculation {
    slots: Arc<Mutex<HashMap<PathBuf, Slot>>>,
    watchers: Arc<Mutex<HashMap<PathBuf, notify::RecommendedWatcher>>>,
}

/// One comparable token for a whole scanned tree -- see
/// `nitro_core::diff::tree_fingerprint`.
pub fn fingerprint(hashes: &HashMap<String, String>) -> String {
    nitro_core::diff::tree_fingerprint(hashes)
}

/// Paths whose churn is nitro's own doing (or scratch no scan reads): events
/// under these never start a speculation, or the daemon would chase its own
/// tail -- graph.json is rewritten by the very run an event triggers.
fn is_ignored_event_path(path: &Path) -> bool {
    path.components().any(|c| {
        matches!(
            c.as_os_str().to_str(),
            Some(".nitro")
                | Some(".git")
                | Some("__pycache__")
                | Some(".pytest_cache")
                | Some("node_modules")
        )
    })
}

impl Speculation {
    /// Try to serve `current_fingerprint` from the store. Awaits an in-flight
    /// speculation first (bounded by `timeout`) rather than racing it -- see
    /// the module doc for why falling through mid-flight would hide failures.
    pub async fn claim(
        &self,
        project: &Path,
        current_fingerprint: &str,
        timeout: Duration,
    ) -> Option<ClientResponse> {
        let waiter = {
            let slots = self.slots.lock().await;
            match slots.get(project) {
                Some(Slot::InFlight(rx)) => Some(rx.clone()),
                _ => None,
            }
        };
        if let Some(mut rx) = waiter {
            // Value flips to true when the speculative run stores its result
            // (or gives up). A timeout here degrades to the normal path.
            let _ = tokio::time::timeout(timeout, rx.wait_for(|done| *done)).await;
        }
        let mut slots = self.slots.lock().await;
        match slots.get(project) {
            Some(Slot::Done { fingerprint, .. }) if fingerprint == current_fingerprint => {
                match slots.remove(project) {
                    Some(Slot::Done { response, .. }) => Some(*response),
                    _ => None,
                }
            }
            _ => None,
        }
    }

    /// Try to serve a TARGETED request (`nitro run <ids>`) from a stored
    /// plain speculation (task #174, step 3). The serve condition is
    /// deliberately narrower than `claim`'s, because this is the one place
    /// the stored answer and the request's shape differ:
    ///
    /// - The tree fingerprint must match exactly, as always.
    /// - Every requested target must be a FULL test id (`file::test`). A
    ///   path target means "whatever pytest collects in that file", and the
    ///   stored run cannot prove it executed all of that -- it only ran its
    ///   selection. Unverifiable completeness = no serve.
    /// - Every requested id must appear in the stored run's
    ///   `executed_test_ids` -- really executed, not cached, not collected.
    ///   A real targeted run executes everything it is handed, so only
    ///   executed results are shape-faithful. One absent id = no serve at
    ///   all; there are no partial serves.
    /// - `-k`/`-x`/`--all`/`--base-ref` requests never reach this function
    ///   (gated at `server::handle_run`): `-k` would need pytest's match
    ///   semantics reimplemented here to filter honestly, `-x` changes
    ///   early-stop semantics, `--all` must never credit the trust ledger
    ///   from a run that wasn't full, and `--base-ref` asks a different
    ///   question entirely.
    ///
    /// A refusal leaves the slot INTACT -- the stored plain result is still
    /// exactly what the next plain request wants. A serve consumes it
    /// (single-shot, like `claim`), and the daemon's re-arm refills it.
    pub async fn claim_targeted(
        &self,
        project: &Path,
        current_fingerprint: &str,
        targets: &[String],
        timeout: Duration,
    ) -> Option<ClientResponse> {
        if targets.is_empty() || targets.iter().any(|t| !t.contains("::")) {
            return None;
        }
        let waiter = {
            let slots = self.slots.lock().await;
            match slots.get(project) {
                Some(Slot::InFlight(rx)) => Some(rx.clone()),
                _ => None,
            }
        };
        if let Some(mut rx) = waiter {
            let _ = tokio::time::timeout(timeout, rx.wait_for(|done| *done)).await;
        }
        let mut slots = self.slots.lock().await;
        let servable = match slots.get(project) {
            Some(Slot::Done {
                fingerprint,
                response,
            }) if fingerprint == current_fingerprint => match response.as_ref() {
                ClientResponse::RunResult(summary) => targets
                    .iter()
                    .all(|t| summary.executed_test_ids.iter().any(|id| id == t)),
                // A stored error is faithful to serve for a PLAIN request
                // (identical shape), but a targeted run might not have hit
                // the same error at all. Fall through.
                _ => false,
            },
            _ => false,
        };
        if !servable {
            return None;
        }
        match slots.remove(project) {
            Some(Slot::Done { response, .. }) => match *response {
                ClientResponse::RunResult(summary) => Some(ClientResponse::RunResult(
                    filter_to_targets(summary, targets),
                )),
                _ => None,
            },
            _ => None,
        }
    }

    /// Start watching `project` if it isn't watched yet. Called from the
    /// request path, so the first `nitro run` against a project arms
    /// speculation for every later edit.
    pub async fn ensure_watching(&self, project: &Path, state: crate::server::SharedProjectState) {
        if matches!(
            std::env::var("NITRO_WATCH").as_deref().map(str::trim),
            Ok("off")
        ) {
            return;
        }
        let mut watchers = self.watchers.lock().await;
        if watchers.contains_key(project) {
            return;
        }
        let (event_tx, mut event_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
        let project_for_filter = project.to_path_buf();
        let mut watcher = match notify::recommended_watcher(
            move |result: Result<notify::Event, notify::Error>| {
                if let Ok(event) = result {
                    if event.paths.iter().any(|p| {
                        !is_ignored_event_path(p.strip_prefix(&project_for_filter).unwrap_or(p))
                    }) {
                        let _ = event_tx.send(());
                    }
                }
            },
        ) {
            Ok(w) => w,
            Err(_) => return, // no watcher backend: feature silently off
        };
        if watcher.watch(project, RecursiveMode::Recursive).is_err() {
            return;
        }
        watchers.insert(project.to_path_buf(), watcher);

        let speculation = self.clone();
        let project = project.to_path_buf();
        tokio::spawn(async move {
            loop {
                if event_rx.recv().await.is_none() {
                    return; // watcher dropped (daemon shutdown)
                }
                // Debounce: an editor save or agent write is a burst of
                // events; let it settle so one speculation covers it.
                loop {
                    match tokio::time::timeout(Duration::from_millis(200), event_rx.recv()).await {
                        Ok(Some(())) => continue,
                        Ok(None) => return,
                        Err(_) => break,
                    }
                }
                speculation.run_speculative(&project, state.clone()).await;
            }
        });
    }

    /// Kick a speculation in the background, without awaiting it. Called
    /// after the daemon serves any plain run -- claimed or executed inline --
    /// because the moment after an answer is exactly when the next ask's
    /// shape is known: the agent's likeliest next request is a confirming
    /// re-run on this very tree (which selects the standing failures, or
    /// nothing), and the pool is warm and idle. `run_speculative`'s own
    /// dedup makes a redundant kick free: an unclaimed result for the same
    /// fingerprint, or an in-flight run, returns immediately.
    pub(crate) fn rearm(&self, project: &Path, state: crate::server::SharedProjectState) {
        let speculation = self.clone();
        let project = project.to_path_buf();
        tokio::spawn(async move {
            speculation.run_speculative(&project, state).await;
        });
    }

    // pub(crate) so server-level tests can seed a slot deterministically
    // (production callers go through the watcher loop or `rearm`).
    pub(crate) async fn run_speculative(
        &self,
        project: &Path,
        state: crate::server::SharedProjectState,
    ) {
        // The kill switch covers every speculation path, not only the
        // watcher: `rearm` calls arrive here too, and NITRO_WATCH=off must
        // mean "the daemon never runs anything I didn't ask for".
        if matches!(
            std::env::var("NITRO_WATCH").as_deref().map(str::trim),
            Ok("off")
        ) {
            return;
        }
        // Scan first: if the tree fingerprints identically to an existing
        // unclaimed result, there is nothing new to speculate about (this is
        // also what stops artifact-write feedback loops after one settle).
        let scan = match crate::run::scan_changes(project, None) {
            Ok(s) => s,
            Err(_) => return,
        };
        let Some(hashes) = scan.scanned_hashes() else {
            return;
        };
        let fp = fingerprint(hashes);
        let (done_tx, done_rx) = tokio_watch::channel(false);
        {
            let mut slots = self.slots.lock().await;
            if let Some(Slot::Done { fingerprint, .. }) = slots.get(project) {
                if *fingerprint == fp {
                    return;
                }
            }
            if matches!(slots.get(project), Some(Slot::InFlight(_))) {
                // A speculation is already running; the debounced event that
                // got us here will be covered by the next edit's events.
                return;
            }
            slots.insert(project.to_path_buf(), Slot::InFlight(done_rx));
        }

        let response =
            crate::server::handle_run_for_speculation(&project.to_string_lossy(), state).await;

        write_speculation_news(project, &response);

        let mut slots = self.slots.lock().await;
        // Store errors too: serving the identical error the request would have
        // produced is still faithful. The fingerprint recorded is the PRE-run
        // tree; a run that wrote scan-visible artifacts changes the tree and
        // the claim simply misses.
        slots.insert(
            project.to_path_buf(),
            Slot::Done {
                fingerprint: fp,
                response: Box::new(response),
            },
        );
        let _ = done_tx.send(true);
    }
}

/// The ambient-push channel: when a background pre-run finds NEW failures,
/// `.nitro/speculation-news.json` carries the one line worth pushing into an
/// agent's context BEFORE it asks -- "your last edit broke test X" arriving
/// with the next prompt instead of after the next run. A hook (see
/// hooks/userpromptsubmit-nitro-news.sh, installed by `nitro init`) reads
/// and CONSUMES it, so delivery is one-shot.
///
/// News means new news only: standing failures are context the agent already
/// has, so a pre-run whose failures are all previously_failing -- or that
/// passed, or errored -- REMOVES the file instead. Every completed pre-run
/// settles the file one way or the other, so it can never describe an older
/// tree than the newest speculation (edits fire the watcher, the watcher
/// re-runs, the file is rewritten or removed).
fn write_speculation_news(project: &Path, response: &ClientResponse) {
    let news_path = project.join(".nitro").join("speculation-news.json");
    let new_failures: Vec<&nitro_core::protocol::TestResult> = match response {
        ClientResponse::RunResult(summary) if summary.failed > 0 => summary
            .failures
            .iter()
            .filter(|f| !f.previously_failing)
            .collect(),
        _ => Vec::new(),
    };
    if new_failures.is_empty() {
        let _ = std::fs::remove_file(&news_path);
        return;
    }
    let items: Vec<serde_json::Value> = new_failures
        .iter()
        .take(5)
        .map(|f| {
            serde_json::json!({
                "id": f.id,
                "suspect_changes": f.suspect_changes,
                "reverting_would_fix": f.reverting_would_fix,
            })
        })
        .collect();
    let payload = serde_json::json!({
        "new_failures": items,
        "total_new_failures": new_failures.len(),
    });
    let _ = std::fs::write(&news_path, payload.to_string());
}

/// The filtered view a targeted claim serves: the stored plain run's summary
/// cut down to exactly the requested ids. Every requested id is known to be
/// in `executed_test_ids` (the caller verified before consuming the slot),
/// so the arithmetic is a pure projection: counts recount the subset,
/// failures/flakes filter to it, and everything that only makes sense for
/// the run-as-a-whole (cached ids, changed files, fallback) is dropped to
/// the shape a real targeted run reports. `speculative` is set by the same
/// server code that labels plain claims.
fn filter_to_targets(
    summary: nitro_core::protocol::RunSummary,
    targets: &[String],
) -> nitro_core::protocol::RunSummary {
    let wanted: std::collections::HashSet<&str> = targets.iter().map(String::as_str).collect();
    let failures: Vec<_> = summary
        .failures
        .into_iter()
        .filter(|f| wanted.contains(f.id.as_str()))
        .collect();
    let flaky_test_ids: Vec<String> = summary
        .flaky_test_ids
        .into_iter()
        .filter(|id| wanted.contains(id.as_str()))
        .collect();
    let failed = failures.len();
    nitro_core::protocol::RunSummary {
        selected: targets.len(),
        total: summary.total,
        passed: targets.len() - failed,
        failed,
        failures,
        fallback_reason: None,
        cached: 0,
        cached_test_ids: vec![],
        flaky_test_ids,
        verified_full_runs: None,
        selection_alarm: None,
        missing_targets: vec![],
        changed_files: vec![],
        speculative: summary.speculative,
        executed_test_ids: targets.to_vec(),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::Arc;
    use tokio::sync::Mutex as TokioMutex;

    fn fixture(dir: &Path) {
        fs::create_dir_all(dir).unwrap();
        fs::write(dir.join("foo.py"), "def add(a, b):\n    return a + b\n").unwrap();
        fs::write(
            dir.join("test_foo.py"),
            "from foo import add\n\ndef test_add():\n    assert add(1, 2) == 3\n",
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
                .current_dir(dir)
                .status()
                .unwrap();
        }
    }

    /// The core speculation contract, with the real run path and a real
    /// project but no filesystem watcher (whose timing the OS owns): a
    /// speculative run stores a result claimable EXACTLY ONCE against the
    /// fingerprint of the tree it ran on; a different tree cannot claim it;
    /// and a second claim gets nothing, so a no-edit re-request behaves
    /// byte-identically to a world without speculation.
    #[tokio::test]
    async fn a_speculative_result_is_claimed_once_and_only_by_the_exact_tree_it_ran_on() {
        let dir =
            std::env::temp_dir().join(format!("nitrod-watch-claim-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fixture(&dir);

        let state: crate::server::SharedProjectState =
            Arc::new(TokioMutex::new(std::collections::HashMap::new()));
        let speculation = Speculation::default();

        speculation.run_speculative(&dir, state.clone()).await;

        let scan = crate::run::scan_changes(&dir, None).unwrap();
        let fp = fingerprint(scan.scanned_hashes().unwrap());

        assert!(
            speculation
                .claim(&dir, "some-other-tree", Duration::from_secs(5))
                .await
                .is_none(),
            "a fingerprint for a different tree must never claim the result"
        );
        let served = speculation.claim(&dir, &fp, Duration::from_secs(5)).await;
        match served {
            Some(ClientResponse::RunResult(summary)) => {
                assert_eq!(summary.passed, 1, "{summary:?}");
            }
            other => panic!("expected the speculative RunResult, got {other:?}"),
        }
        assert!(
            speculation
                .claim(&dir, &fp, Duration::from_secs(5))
                .await
                .is_none(),
            "claiming is single-shot -- a second identical request must fall through \
             to the normal path exactly as it would without speculation"
        );
    }

    /// The re-arm contract (task #174, step 1): after a claim empties the
    /// slot, a fresh speculation on the SAME tree must store the follow-up
    /// answer -- the one a confirming no-edit re-run would compute inline
    /// ("0 selected": the first run consumed the diff and advanced the
    /// baseline at its own completion). The wrong-serve property is
    /// untouched: the follow-up is claimable only by the exact same tree,
    /// exactly once.
    #[tokio::test]
    async fn a_rearmed_speculation_precomputes_the_confirming_rerun() {
        let dir =
            std::env::temp_dir().join(format!("nitrod-watch-rearm-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fixture(&dir);

        let state: crate::server::SharedProjectState =
            Arc::new(TokioMutex::new(std::collections::HashMap::new()));
        let speculation = Speculation::default();

        speculation.run_speculative(&dir, state.clone()).await;
        let scan = crate::run::scan_changes(&dir, None).unwrap();
        let fp = fingerprint(scan.scanned_hashes().unwrap());
        let first = speculation.claim(&dir, &fp, Duration::from_secs(5)).await;
        assert!(first.is_some(), "the initial speculation must be claimable");

        // What `rearm` spawns, awaited directly so the test owns the timing.
        speculation.run_speculative(&dir, state.clone()).await;

        assert!(
            speculation
                .claim(&dir, "some-other-tree", Duration::from_secs(5))
                .await
                .is_none(),
            "re-arming must not weaken the exact-fingerprint serve condition"
        );
        let followup = speculation.claim(&dir, &fp, Duration::from_secs(5)).await;
        match followup {
            Some(ClientResponse::RunResult(summary)) => {
                assert_eq!(
                    summary.selected, 0,
                    "the confirming re-run's answer is '0 selected' -- the first \
                     run consumed the diff: {summary:?}"
                );
            }
            other => panic!("expected the re-armed RunResult, got {other:?}"),
        }
        assert!(
            speculation
                .claim(&dir, &fp, Duration::from_secs(5))
                .await
                .is_none(),
            "the re-armed result is single-shot like any other"
        );
    }

    /// The targeted-claim serve condition (task #174, step 3), all four
    /// rules against a real stored speculation whose one executed test is
    /// `test_foo.py::test_add`:
    ///
    /// 1. a path-form target is refused (completeness unverifiable),
    /// 2. an id the stored run did not execute refuses the WHOLE request,
    /// 3. both refusals leave the slot intact for the next plain claim,
    /// 4. a fully-verifiable request is served as a filtered view and
    ///    consumes the slot.
    #[tokio::test]
    async fn a_targeted_claim_serves_only_fully_verifiable_full_id_requests() {
        let dir = std::env::temp_dir().join(format!(
            "nitrod-watch-targeted-claim-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fixture(&dir);

        let state: crate::server::SharedProjectState =
            Arc::new(TokioMutex::new(std::collections::HashMap::new()));
        let speculation = Speculation::default();
        speculation.run_speculative(&dir, state.clone()).await;

        let scan = crate::run::scan_changes(&dir, None).unwrap();
        let fp = fingerprint(scan.scanned_hashes().unwrap());
        let five = Duration::from_secs(5);

        assert!(
            speculation
                .claim_targeted(&dir, &fp, &["test_foo.py".to_string()], five)
                .await
                .is_none(),
            "a path target's collection contents are unverifiable from a stored run"
        );
        assert!(
            speculation
                .claim_targeted(
                    &dir,
                    &fp,
                    &[
                        "test_foo.py::test_add".to_string(),
                        "test_foo.py::test_absent".to_string()
                    ],
                    five
                )
                .await
                .is_none(),
            "one unexecuted id refuses the whole request -- no partial serves"
        );
        assert!(
            speculation
                .claim_targeted(
                    &dir,
                    "some-other-tree",
                    &["test_foo.py::test_add".to_string()],
                    five
                )
                .await
                .is_none(),
            "the exact-fingerprint rule applies to targeted claims unchanged"
        );

        let served = speculation
            .claim_targeted(&dir, &fp, &["test_foo.py::test_add".to_string()], five)
            .await;
        match served {
            Some(ClientResponse::RunResult(summary)) => {
                assert_eq!(summary.selected, 1, "{summary:?}");
                assert_eq!(summary.passed, 1, "{summary:?}");
                assert_eq!(summary.failed, 0, "{summary:?}");
                assert_eq!(summary.cached, 0, "a targeted serve reports no cache");
            }
            other => panic!("expected the filtered RunResult, got {other:?}"),
        }
        assert!(
            speculation.claim(&dir, &fp, five).await.is_none(),
            "a targeted serve consumes the slot like any claim -- the refusals \
             above must NOT have consumed it, or this assertion would have been \
             unreachable via the serve"
        );
    }
}
