//! `nitro bisect-order <test_id>`: name the test an order-dependent failure
//! depends on.
//!
//! The trap this diagnoses, from a real incident: click's pager tests fail
//! whenever they run without an earlier test having imported
//! `click._termui_impl` -- so they fail in an isolated selective batch, fail
//! alone, pass under the full suite, and an agent chases its own edit for a
//! bug that is test-suite plumbing. The two shapes:
//!
//! - NEEDS-ENABLER: fails alone, passes when some predecessor runs first
//!   (click's shape). The bisect finds a predecessor whose presence fixes it.
//! - POLLUTION: passes alone, fails when some predecessor runs first. The
//!   bisect finds a predecessor whose presence breaks it.
//!
//! Ground truth is PLAIN pytest throughout -- no nitro selection, no warm
//! worker, no caching -- because the question is about pytest's own
//! execution order and answering it through the machinery under suspicion
//! would be circular. Cost is log2(N) pytest runs of at most N/2 tests,
//! explicitly an agent-invoked diagnostic, not something any run does
//! automatically.
//!
//! The bisect assumes ONE dominating counterpart test; entangled multi-test
//! dependencies converge on one true member of the set (each split keeps a
//! half that still flips the outcome only if a counterpart is in it), which
//! is still an actionable name. When no half reproduces, it says so instead
//! of guessing.

use anyhow::{bail, Context, Result};
use std::path::Path;
use std::process::Command;

pub fn run(project: &Path, failing_test: &str) -> Result<()> {
    let python = nitrod::worker::python_interpreter(project);

    println!("collecting the suite's order (plain pytest)...");
    let all = collect_order(project, &python)?;
    let position = all
        .iter()
        .position(|id| id == failing_test)
        .with_context(|| {
            format!("{failing_test} is not in pytest's collection (typo, or not collected here)")
        })?;
    let predecessors: Vec<String> = all[..position].to_vec();
    if predecessors.is_empty() {
        bail!("{failing_test} is the suite's first test -- nothing precedes it to depend on");
    }

    println!("running {failing_test} alone...");
    let alone_passes = pytest_passes(project, &python, &[failing_test.to_string()])?;

    // In NEEDS-ENABLER mode we search for a predecessor subset that makes it
    // PASS; in POLLUTION mode, one that makes it FAIL. Same bisect, opposite
    // target outcome.
    let looking_for_pass = !alone_passes;
    let mode = if looking_for_pass {
        "needs-enabler (fails alone)"
    } else {
        "pollution (passes alone)"
    };
    println!(
        "mode: {mode} -- bisecting {} predecessor test(s)...",
        predecessors.len()
    );

    // The whole predecessor set must reproduce the counterpart outcome, or
    // there is no order dependence to find in this direction.
    let with_all = pytest_passes_with_prefix(project, &python, &predecessors, failing_test)?;
    if with_all != looking_for_pass {
        if alone_passes {
            println!(
                "{failing_test} passes alone AND with every predecessor -- no order dependence \
                 reproduced here. If it failed in a nitro batch, the batch's WORKER state \
                 (not pytest order) may be the difference; try NITRO_ISOLATE=fork."
            );
        } else {
            println!(
                "{failing_test} fails alone AND with every predecessor -- that is a plain \
                 failing test, not an order dependence."
            );
        }
        return Ok(());
    }

    let mut candidates = predecessors;
    while candidates.len() > 1 {
        let mid = candidates.len() / 2;
        let first_half: Vec<String> = candidates[..mid].to_vec();
        println!(
            "  {} candidate(s) left, testing a half of {}...",
            candidates.len(),
            first_half.len()
        );
        let outcome = pytest_passes_with_prefix(project, &python, &first_half, failing_test)?;
        candidates = if outcome == looking_for_pass {
            first_half
        } else {
            candidates[mid..].to_vec()
        };
    }
    let culprit = &candidates[0];
    // Confirm the single test really flips the outcome -- a multi-test
    // entanglement can leave the bisect holding one insufficient member.
    let confirmed =
        pytest_passes_with_prefix(project, &python, &candidates, failing_test)? == looking_for_pass;
    if looking_for_pass {
        if confirmed {
            println!(
                "VERDICT: {failing_test} DEPENDS ON {culprit} running first -- alone it fails, \
                 preceded by that one test it passes. The dependency lives in the suite \
                 (shared import/fixture side effect), not in your change."
            );
        } else {
            println!(
                "VERDICT: {failing_test} needs MORE THAN ONE predecessor ({culprit} is involved \
                 but not sufficient alone) -- an entangled setup chain. Run it via the full \
                 suite (`nitro run --all`) until the suite's ordering is fixed."
            );
        }
    } else if confirmed {
        println!(
            "VERDICT: {culprit} POLLUTES {failing_test} -- the failure appears exactly when \
             that test runs first. The bug is leaked state in {culprit} (or a fixture it \
             uses), not in {failing_test}."
        );
    } else {
        println!(
            "VERDICT: pollution reproduced only with several predecessors together \
             ({culprit} is involved) -- leaked state accumulates across tests."
        );
    }
    Ok(())
}

fn collect_order(project: &Path, python: &Path) -> Result<Vec<String>> {
    let output = Command::new(python)
        .args(["-m", "pytest", "--collect-only", "-q"])
        .current_dir(project)
        .output()
        .context("could not run pytest --collect-only")?;
    let ids: Vec<String> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::trim)
        .filter(|l| l.contains("::"))
        .map(str::to_string)
        .collect();
    if ids.is_empty() {
        bail!(
            "pytest collected nothing: {}",
            String::from_utf8_lossy(&output.stderr)
                .lines()
                .last()
                .unwrap_or("")
        );
    }
    Ok(ids)
}

fn pytest_passes(project: &Path, python: &Path, ids: &[String]) -> Result<bool> {
    let output = Command::new(python)
        .args(["-m", "pytest", "-q", "--tb=no", "-p", "no:cacheprovider"])
        .args(ids)
        .current_dir(project)
        .output()
        .context("could not run pytest")?;
    // Exit 0 = all passed; 1 = failures (a verdict); anything else means the
    // run itself broke, which must not be read as either outcome.
    match output.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        code => bail!(
            "pytest exited {code:?} without a verdict: {}",
            String::from_utf8_lossy(&output.stdout)
                .lines()
                .last()
                .unwrap_or("")
        ),
    }
}

/// Run `prefix..., failing` in exactly that order and report whether the
/// FAILING test passed (its individual outcome, not the batch's: a prefix
/// test that fails on its own must not be misread as the target failing).
fn pytest_passes_with_prefix(
    project: &Path,
    python: &Path,
    prefix: &[String],
    failing: &str,
) -> Result<bool> {
    let output = Command::new(python)
        .args([
            "-m",
            "pytest",
            "-q",
            "--tb=no",
            "-rA",
            "-p",
            "no:cacheprovider",
        ])
        .args(prefix)
        .arg(failing)
        .current_dir(project)
        .output()
        .context("could not run pytest")?;
    // -rA lists every test with its outcome in the short summary; find the
    // failing test's own line. PASSED/FAILED prefixes are stable pytest
    // vocabulary.
    let stdout = String::from_utf8_lossy(&output.stdout);
    for line in stdout.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("PASSED ") {
            if rest.split_whitespace().next() == Some(failing) {
                return Ok(true);
            }
        }
        if let Some(rest) = line
            .strip_prefix("FAILED ")
            .or_else(|| line.strip_prefix("ERROR "))
        {
            if rest.split(" - ").next().map(str::trim) == Some(failing) {
                return Ok(false);
            }
        }
    }
    bail!(
        "pytest's summary never mentioned {failing} -- collection may have failed: {}",
        stdout.lines().last().unwrap_or("")
    )
}
