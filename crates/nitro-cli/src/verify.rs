//! `nitro verify`: the one call that answers "is this edit safe?".
//!
//! Every agent's post-edit loop asks the same three questions -- do the
//! impacted tests pass, do the types check, does lint object -- and today it
//! orchestrates them as separate commands. This runs the impacted-test run
//! and the static checkers CONCURRENTLY on the same warm daemon and returns
//! one verdict: `safe` iff every part came back clean. One command, one JSON
//! object, one exit code.
//!
//! Composition, not reimplementation: the test half is exactly
//! `daemon::run` (same selection, same speculation claims, same session
//! accounting) and the checker half is exactly `check::collect` -- so a
//! verify verdict can never disagree with what `nitro run` and
//! `nitro check` would have said separately. The checkers run on a blocking
//! thread because they are synchronous subprocess calls; the test run is
//! async against the daemon socket; `tokio::join!` overlaps them, so verify
//! costs max(tests, checks), not their sum.
//!
//! "No checkers configured" still verifies: the checker half reports zero
//! issues from zero checkers, the verdict is carried by the tests alone,
//! and the output says which parts actually ran -- silence about scope is
//! how a verdict overstates itself.

use anyhow::Result;
use nitro_core::protocol::ClientResponse;
use serde::Serialize;
use std::path::{Path, PathBuf};

use crate::check::{self, CheckReport};

#[derive(Serialize)]
pub struct VerifyReport {
    /// The one-word answer: tests passed AND every checker came back clean.
    pub safe: bool,
    /// The test half of the verdict alone (safe = tests_ok && checks clean).
    pub tests_ok: bool,
    /// The full run summary, exactly as `nitro run --json` would emit it --
    /// or the error string when the run itself could not complete (which is
    /// always `safe: false`; an unrunnable state is not a safe one).
    pub run: serde_json::Value,
    pub check: CheckReport,
}

/// The presentation-free core `nitro verify` and the MCP server both call.
/// Returns the report plus the human one-line test summary (the CLI prints
/// it; MCP callers read the structured `run` payload instead).
pub async fn collect(project: &Path, base_ref: Option<&str>) -> (VerifyReport, String) {
    let project_for_check: PathBuf = project.to_path_buf();
    let check_task = tokio::task::spawn_blocking(move || check::collect(&project_for_check));
    let run_task = crate::daemon::run(
        project,
        base_ref,
        false,
        Vec::new(),
        Vec::new(),
        false,
        false,
    );
    let (run_response, check_report) = tokio::join!(run_task, check_task);
    let check_report = check_report.expect("checker thread must not panic");

    let (run_value, tests_ok, test_line) = match run_response {
        Ok(ClientResponse::RunResult(summary)) => {
            let ok = summary.failed == 0;
            let line = format!(
                "tests: {} selected, {} passed, {} failed{}",
                summary.selected,
                summary.passed,
                summary.failed,
                if summary.speculative {
                    " (served from a background pre-run)"
                } else {
                    ""
                }
            );
            (serde_json::json!(summary), ok, line)
        }
        Ok(ClientResponse::Error { message }) => (
            serde_json::json!({ "error": message.clone() }),
            false,
            format!("tests: could not run -- {message}"),
        ),
        Err(e) => {
            let message = format!("{e:#}");
            (
                serde_json::json!({ "error": message.clone() }),
                false,
                format!("tests: could not run -- {message}"),
            )
        }
    };

    let checks_ok =
        check_report.issues_total == 0 && check_report.checkers.iter().all(|c| c.status != "error");
    (
        VerifyReport {
            safe: tests_ok && checks_ok,
            tests_ok,
            run: run_value,
            check: check_report,
        },
        test_line,
    )
}

pub async fn run(project: &Path, base_ref: Option<&str>, json: bool) -> Result<()> {
    let (report, test_line) = collect(project, base_ref).await;

    if json {
        println!("{}", serde_json::json!({ "verify": &report }));
    } else {
        // Verdict first -- it IS the answer; everything after is evidence.
        if report.safe {
            let scope: Vec<&str> = std::iter::once("tests")
                .chain(report.check.checkers.iter().map(|c| c.name.as_str()))
                .collect();
            println!("VERDICT: safe ({} clean)", scope.join(", "));
        } else {
            let mut reasons: Vec<String> = Vec::new();
            if !report.tests_ok {
                reasons.push("test failures".to_string());
            }
            for c in &report.check.checkers {
                if c.issues > 0 {
                    reasons.push(format!("{} {} issue(s)", c.issues, c.name));
                } else if c.status == "error" {
                    reasons.push(format!("{} could not run", c.name));
                }
            }
            println!("VERDICT: not safe -- {}", reasons.join(", "));
        }
        println!("  {test_line}");
        for c in &report.check.checkers {
            let verdict = match c.status.as_str() {
                "ok" => "ok".to_string(),
                "issues" => format!("{} issue(s)", c.issues),
                other => other.to_string(),
            };
            println!("  {}: {} ({}ms)", c.name, verdict, c.millis);
            for line in c.detail.iter().take(10) {
                println!("    {line}");
            }
        }
        if report.check.checkers.is_empty() {
            println!("  checkers: none configured in this project -- verdict covers tests only");
        }
    }

    if !report.safe {
        std::process::exit(1);
    }
    Ok(())
}
