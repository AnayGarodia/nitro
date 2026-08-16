//! `nitro check`: the project's own static checkers, one warm verdict.
//!
//! Agents run `mypy`/`ruff` almost as often as tests, and pay the same cold
//! tax every time. Measured on hypothesis (mid-size, fully typed): plain
//! `mypy` with a warm incremental cache still takes 1.5s after an edit;
//! `dmypy` answers the same question in 0.25s -- and the gap grows with repo
//! size (on click-sized repos the two are within 30ms of each other, which
//! is exactly why this command reports HOW it ran, not just the verdict).
//! `ruff` needs no warming at all (64ms cold on a real repo), so it simply
//! joins the verdict.
//!
//! ## Only the project's own checkers
//!
//! A checker runs ONLY when the project configures it (`[tool.ruff]` /
//! `ruff.toml`, `[tool.mypy]` / `mypy.ini` / `[mypy]` in setup.cfg).
//! Running ruff's default opinions against a repo that never adopted ruff
//! produces noise the maintainers didn't ask for -- worse than useless to an
//! agent, which would dutifully "fix" style the project doesn't want.
//! No configured checkers is a clean exit with a hint, not an error.
//!
//! ## Semantics are never silently changed
//!
//! dmypy rejects some legitimate mypy configs (found live: hypothesis sets
//! `follow_imports = "silent"`, which dmypy does not support). Overriding
//! the option would change which errors are reported -- an agent chasing
//! errors the project's own `mypy` run would never show. So dmypy rejection
//! falls back to plain incremental `mypy` (same config, same semantics,
//! slower) and the output says so. The dmypy status file lives under
//! `.nitro/` so the daemon never litters the target repo's root.

use anyhow::{Context, Result};
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

#[derive(Serialize)]
pub struct CheckerReport {
    pub name: String,
    /// "ok" | "issues" | "skipped" | "error"
    pub status: String,
    /// Issue count when status == "issues".
    pub issues: usize,
    pub millis: u128,
    /// How the verdict was produced ("dmypy warm", "mypy incremental
    /// fallback: <why>", "ruff") or why nothing ran ("configured but mypy is
    /// not installed").
    pub via: String,
    /// Verbatim checker output lines an agent acts on (error lines, capped).
    pub detail: Vec<String>,
}

#[derive(Serialize)]
pub struct CheckReport {
    pub checkers: Vec<CheckerReport>,
    pub issues_total: usize,
}

/// How many verbatim error lines each checker may print/carry. Enough to act
/// on, small enough to never flood an agent's context; the count line always
/// states the real total.
const DETAIL_CAP: usize = 40;

/// Run every configured checker and gather the combined report -- the
/// presentation-free core `nitro check` and the MCP server both call.
pub fn collect(project: &Path) -> CheckReport {
    let mut checkers = Vec::new();
    if ruff_configured(project) {
        checkers.push(run_ruff(project));
    }
    if mypy_configured(project) {
        checkers.push(run_mypy(project));
    }
    if tsc_configured(project) {
        checkers.push(run_tsc(project));
    }
    CheckReport {
        issues_total: checkers.iter().map(|c| c.issues).sum(),
        checkers,
    }
}

pub fn run(project: &Path, json: bool) -> Result<i32> {
    let report = collect(project);

    if json {
        println!("{}", serde_json::json!({ "check": report }));
    } else if report.checkers.is_empty() {
        println!(
            "nitro check: no checkers configured -- this project defines neither \
             [tool.ruff]/ruff.toml nor [tool.mypy]/mypy.ini, and nitro only ever \
             runs the checkers a project has adopted itself"
        );
    } else {
        for c in &report.checkers {
            let verdict = match c.status.as_str() {
                "ok" => "ok".to_string(),
                "issues" => format!("{} issue(s)", c.issues),
                other => other.to_string(),
            };
            println!("{}: {} ({}, {}ms)", c.name, verdict, c.via, c.millis);
            for line in &c.detail {
                println!("  {line}");
            }
        }
    }

    let hard_error = report.checkers.iter().any(|c| c.status == "error");
    Ok(if report.issues_total > 0 || hard_error {
        1
    } else {
        0
    })
}

fn ruff_configured(project: &Path) -> bool {
    project.join("ruff.toml").exists()
        || project.join(".ruff.toml").exists()
        || file_contains(&project.join("pyproject.toml"), "[tool.ruff")
}

fn mypy_configured(project: &Path) -> bool {
    project.join("mypy.ini").exists()
        || project.join(".mypy.ini").exists()
        || file_contains(&project.join("pyproject.toml"), "[tool.mypy")
        || file_contains(&project.join("setup.cfg"), "[mypy]")
}

fn file_contains(path: &Path, needle: &str) -> bool {
    std::fs::read_to_string(path).is_ok_and(|s| s.contains(needle))
}

/// Prefer the project's own virtualenv installation of a tool over whatever
/// is ambient on PATH -- the venv's version is the one whose findings match
/// the project's CI. Falls back to the bare name (PATH resolution).
fn tool_path(project: &Path, tool: &str) -> PathBuf {
    for venv in [".venv", "venv"] {
        let candidate = project.join(venv).join("bin").join(tool);
        if candidate.exists() {
            return candidate;
        }
    }
    PathBuf::from(tool)
}

fn tool_missing_report(name: &str, started: Instant) -> CheckerReport {
    CheckerReport {
        name: name.to_string(),
        status: "skipped".to_string(),
        issues: 0,
        millis: started.elapsed().as_millis(),
        via: format!("configured but {name} is not installed (not in the project venv or on PATH)"),
        detail: vec![],
    }
}

fn run_ruff(project: &Path) -> CheckerReport {
    let started = Instant::now();
    let output = match Command::new(tool_path(project, "ruff"))
        // --extend-exclude ADDS to the project's own exclude list (--exclude
        // would replace it): nitro's materialized scaffolding under .nitro/
        // must never surface as the project's lint findings, and .nitro is
        // not in ruff's default exclude set. mypy needs no equivalent -- it
        // skips dot-directories during discovery on its own.
        .args([
            "check",
            "--output-format=concise",
            "--extend-exclude",
            ".nitro",
            ".",
        ])
        .current_dir(project)
        .output()
    {
        Ok(o) => o,
        Err(_) => return tool_missing_report("ruff", started),
    };
    let stdout = String::from_utf8_lossy(&output.stdout);
    // Concise format: one "path:line:col: CODE message" line per finding,
    // plus a trailing "Found N errors." summary this count deliberately
    // recomputes instead of parsing.
    let issue_lines: Vec<String> = stdout
        .lines()
        .filter(|l| !l.is_empty() && !l.starts_with("Found ") && !l.starts_with("[*]"))
        .map(str::to_string)
        .collect();
    match output.status.code() {
        Some(0) => CheckerReport {
            name: "ruff".into(),
            status: "ok".into(),
            issues: 0,
            millis: started.elapsed().as_millis(),
            via: "ruff".into(),
            detail: vec![],
        },
        Some(1) => CheckerReport {
            name: "ruff".into(),
            status: "issues".into(),
            issues: issue_lines.len(),
            millis: started.elapsed().as_millis(),
            via: "ruff".into(),
            detail: capped(issue_lines),
        },
        _ => CheckerReport {
            name: "ruff".into(),
            status: "error".into(),
            issues: 0,
            millis: started.elapsed().as_millis(),
            via: "ruff crashed or was misconfigured".into(),
            detail: capped(
                String::from_utf8_lossy(&output.stderr)
                    .lines()
                    .map(str::to_string)
                    .collect(),
            ),
        },
    }
}

fn tsc_configured(project: &Path) -> bool {
    project.join("tsconfig.json").exists()
}

/// TypeScript's own warm path: `--incremental` keeps a build-info file (under
/// `.nitro/`, never the target tree) so a recheck after an edit re-types only
/// what the edit reaches -- tsc's dmypy equivalent, no daemon needed.
/// `--noEmit` because this is a checker, not a build. The project's own
/// `node_modules/.bin/tsc` is preferred over any global for the same reason
/// as the Python tools: its findings are the ones the project's CI sees.
fn run_tsc(project: &Path) -> CheckerReport {
    let started = Instant::now();
    let local = project.join("node_modules/.bin/tsc");
    let tsc = if local.exists() {
        local
    } else {
        PathBuf::from("tsc")
    };
    let _ = std::fs::create_dir_all(project.join(".nitro"));
    let output = match Command::new(&tsc)
        .args([
            "--noEmit",
            "--incremental",
            "--tsBuildInfoFile",
            ".nitro/tsbuildinfo",
            "--pretty",
            "false",
        ])
        .current_dir(project)
        .output()
    {
        Ok(o) => o,
        Err(_) => return tool_missing_report("tsc", started),
    };
    let stdout = String::from_utf8_lossy(&output.stdout);
    // --pretty false gives one machine-shaped line per finding:
    // "path(line,col): error TSxxxx: message".
    let error_lines: Vec<String> = stdout
        .lines()
        .filter(|l| l.contains(": error TS"))
        .map(str::to_string)
        .collect();
    let (status, issues) = match (output.status.code(), error_lines.is_empty()) {
        (Some(0), _) => ("ok", 0),
        (_, false) => ("issues", error_lines.len()),
        // Nonzero with no parseable error lines: a config problem, not type
        // findings -- hand over whatever tsc said.
        _ => ("error", 0),
    };
    let detail = if status == "error" {
        capped(stdout.lines().map(str::to_string).collect())
    } else {
        capped(error_lines)
    };
    CheckerReport {
        name: "tsc".into(),
        status: status.into(),
        issues,
        millis: started.elapsed().as_millis(),
        via: "tsc --incremental (build info under .nitro/)".into(),
        detail,
    }
}

fn run_mypy(project: &Path) -> CheckerReport {
    let started = Instant::now();
    let targets = mypy_targets(project);
    let status_file = project.join(".nitro").join("dmypy.json");
    let _ = std::fs::create_dir_all(project.join(".nitro"));

    let dmypy = Command::new(tool_path(project, "dmypy"))
        .arg("--status-file")
        .arg(&status_file)
        .args(["run", "--"])
        .args(&targets)
        .current_dir(project)
        .output();

    match dmypy {
        Err(_) => {
            // dmypy binary absent entirely: try plain mypy before giving up.
            match mypy_fallback(project, &targets, "dmypy is not installed", started) {
                Some(report) => report,
                None => tool_missing_report("mypy", started),
            }
        }
        Ok(output) => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let stdout = String::from_utf8_lossy(&output.stdout);
            // dmypy prints its own capability complaints ("... not supported")
            // and daemon-management failures on stderr/stdout with exit code 2,
            // the same code mypy uses for a blocking config/crash error. Only
            // the daemon-specific complaints justify the fallback; a genuine
            // config error would fail identically under plain mypy, so
            // falling back would just pay the slow path to see the same
            // message.
            let daemon_specific = stderr.contains("not supported")
                || stdout.contains("not supported")
                || stderr.contains("Daemon crashed")
                || stdout.contains("Daemon crashed");
            if output.status.code() == Some(2) && daemon_specific {
                let why = stdout
                    .lines()
                    .chain(stderr.lines())
                    .find(|l| !l.is_empty())
                    .unwrap_or("dmypy rejected this project's config")
                    .to_string();
                return mypy_fallback(project, &targets, &why, started)
                    .unwrap_or_else(|| tool_missing_report("mypy", started));
            }
            mypy_report(
                &stdout,
                output.status.code(),
                format!("dmypy warm, checking {}", targets.join(" ")),
                started,
            )
        }
    }
}

/// Plain incremental `mypy` with the project's own config -- the semantics
/// dmypy could not honor, at incremental-cache speed. Returns None when the
/// mypy binary is missing too.
fn mypy_fallback(
    project: &Path,
    targets: &[String],
    why: &str,
    started: Instant,
) -> Option<CheckerReport> {
    let output = Command::new(tool_path(project, "mypy"))
        .args(targets)
        .current_dir(project)
        .output()
        .ok()?;
    Some(mypy_report(
        &String::from_utf8_lossy(&output.stdout),
        output.status.code(),
        format!("mypy incremental fallback: {why}"),
        started,
    ))
}

fn mypy_report(stdout: &str, code: Option<i32>, via: String, started: Instant) -> CheckerReport {
    let error_lines: Vec<String> = stdout
        .lines()
        .filter(|l| l.contains(": error:"))
        .map(str::to_string)
        .collect();
    let (status, issues) = match code {
        Some(0) => ("ok", 0),
        Some(1) => ("issues", error_lines.len()),
        _ => ("error", 0),
    };
    let detail = if status == "error" {
        // A blocking error (bad config, syntax error in a checked file) is
        // reported on stdout too; hand the agent whatever mypy said.
        capped(stdout.lines().map(str::to_string).collect())
    } else {
        capped(error_lines.clone())
    };
    CheckerReport {
        name: "mypy".into(),
        status: status.into(),
        issues,
        millis: started.elapsed().as_millis(),
        via,
        detail,
    }
}

/// What to hand mypy. First choice: the directories nitro's own dependency
/// graph says the tests actually execute -- the graph's known source files,
/// grouped by top-level component, each group narrowed to its longest common
/// directory. On hypothesis that yields `hypothesis/src/hypothesis` where a
/// filesystem guess picked `whole_repo_tests` (a sibling package that happens
/// to sit at the root) -- and "0 issues" against the wrong directory is
/// false confidence, the exact failure mode this project exists to prevent.
/// Every run prints which targets it checked for the same reason.
///
/// Filesystem fallback (fresh project, no graph yet): `src/` when the
/// project has one, else top-level packages, else `.`. Deliberately NOT
/// parsed from `[tool.mypy] files=`: mypy reads its own config either way;
/// these paths only matter where no `files` is set -- and there, bare
/// `mypy` with no arguments refuses to run at all.
fn mypy_targets(project: &Path) -> Vec<String> {
    let graph = nitrod::persist::load(project);
    let mut group_dirs: std::collections::BTreeMap<String, String> =
        std::collections::BTreeMap::new();
    for file in graph.known_files() {
        if !file.ends_with(".py")
            || nitro_core::graph::is_test_file_path(&file)
            || file.rsplit('/').next() == Some("conftest.py")
        {
            continue;
        }
        let dir = file.rsplit_once('/').map_or("", |(d, _)| d).to_string();
        let top = file.split('/').next().unwrap_or("").to_string();
        group_dirs
            .entry(top)
            .and_modify(|common| *common = common_dir(common, &dir))
            .or_insert(dir);
    }
    let graph_targets: Vec<String> = group_dirs
        .into_values()
        .map(|d| if d.is_empty() { ".".to_string() } else { d })
        .collect();
    if !graph_targets.is_empty() {
        // A single "." group (root-level modules) subsumes everything else.
        if graph_targets.iter().any(|t| t == ".") {
            return vec![".".to_string()];
        }
        return graph_targets;
    }

    if project.join("src").is_dir() {
        return vec!["src".to_string()];
    }
    let mut packages: Vec<String> = std::fs::read_dir(project)
        .map(|entries| {
            entries
                .filter_map(|e| e.ok())
                .filter(|e| e.path().join("__init__.py").exists())
                .filter_map(|e| e.file_name().into_string().ok())
                .filter(|name| !name.starts_with('.'))
                .collect()
        })
        .unwrap_or_default();
    packages.sort();
    if packages.is_empty() {
        vec![".".to_string()]
    } else {
        packages
    }
}

/// Longest common '/'-separated directory prefix of two relative dirs.
fn common_dir(a: &str, b: &str) -> String {
    let mut common: Vec<&str> = Vec::new();
    for (x, y) in a.split('/').zip(b.split('/')) {
        if x != y || x.is_empty() {
            break;
        }
        common.push(x);
    }
    common.join("/")
}

fn capped(mut lines: Vec<String>) -> Vec<String> {
    if lines.len() > DETAIL_CAP {
        let dropped = lines.len() - DETAIL_CAP;
        lines.truncate(DETAIL_CAP);
        lines.push(format!("... and {dropped} more line(s)"));
    }
    lines
}

pub fn check_command(project: &Path, json: bool) -> Result<()> {
    let code = run(project, json).context("nitro check failed to run")?;
    if code != 0 {
        std::process::exit(code);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Same convention as nitrod's server tests: a pid-plus-counter-named dir
    /// under the OS temp dir, removed on drop. No tempfile dependency.
    struct TempProject(PathBuf);
    impl TempProject {
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TempProject {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn temp_project() -> TempProject {
        use std::sync::atomic::{AtomicU32, Ordering};
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "nitro-check-test-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).expect("create temp project dir");
        TempProject(dir)
    }

    #[test]
    fn checkers_run_only_when_the_project_configures_them() {
        let dir = temp_project();
        assert!(!ruff_configured(dir.path()));
        assert!(!mypy_configured(dir.path()));

        std::fs::write(
            dir.path().join("pyproject.toml"),
            "[tool.ruff]\nline-length = 100\n",
        )
        .unwrap();
        assert!(ruff_configured(dir.path()));
        assert!(!mypy_configured(dir.path()));

        std::fs::write(dir.path().join("mypy.ini"), "[mypy]\n").unwrap();
        assert!(mypy_configured(dir.path()));
    }

    #[test]
    fn setup_cfg_mypy_section_counts_as_configured() {
        let dir = temp_project();
        std::fs::write(dir.path().join("setup.cfg"), "[mypy]\nstrict = True\n").unwrap();
        assert!(mypy_configured(dir.path()));
        // ...but an unrelated setup.cfg does not.
        std::fs::write(dir.path().join("setup.cfg"), "[metadata]\nname = x\n").unwrap();
        assert!(!mypy_configured(dir.path()));
    }

    #[test]
    fn mypy_targets_prefer_src_then_packages_then_dot() {
        let dir = temp_project();
        assert_eq!(mypy_targets(dir.path()), vec![".".to_string()]);

        std::fs::create_dir(dir.path().join("mypkg")).unwrap();
        std::fs::write(dir.path().join("mypkg/__init__.py"), "").unwrap();
        assert_eq!(mypy_targets(dir.path()), vec!["mypkg".to_string()]);

        std::fs::create_dir(dir.path().join("src")).unwrap();
        assert_eq!(mypy_targets(dir.path()), vec!["src".to_string()]);
    }

    #[test]
    fn mypy_targets_follow_the_graphs_known_source_files_when_a_graph_exists() {
        let dir = temp_project();
        // A nested layout the filesystem heuristic gets wrong (hypothesis
        // shape): the real sources live two levels down, a decoy package
        // sits at the root.
        std::fs::create_dir(dir.path().join("decoy_tests")).unwrap();
        std::fs::write(dir.path().join("decoy_tests/__init__.py"), "").unwrap();

        let mut graph = nitro_core::graph::DependencyGraph::new();
        graph.record_coverage(
            "hypothesis/tests/test_core.py::test_x",
            &[
                "hypothesis/src/hypothesis/core.py".to_string(),
                "hypothesis/src/hypothesis/control.py".to_string(),
                "hypothesis/tests/test_core.py".to_string(),
                "hypothesis/tests/conftest.py".to_string(),
            ],
        );
        nitrod::persist::save(dir.path(), &mut graph).unwrap();

        // Test files and conftest excluded, remaining files narrowed to
        // their longest common directory -- not the decoy.
        assert_eq!(
            mypy_targets(dir.path()),
            vec!["hypothesis/src/hypothesis".to_string()]
        );
    }

    #[test]
    fn common_dir_narrows_to_the_shared_prefix() {
        assert_eq!(common_dir("a/b/c", "a/b/d"), "a/b");
        assert_eq!(common_dir("a/b", "a/b"), "a/b");
        assert_eq!(common_dir("a", "b"), "");
        assert_eq!(common_dir("", "a/b"), "");
    }

    #[test]
    fn detail_lines_are_capped_with_an_honest_remainder() {
        let lines: Vec<String> = (0..50).map(|i| format!("line {i}")).collect();
        let capped = capped(lines);
        assert_eq!(capped.len(), DETAIL_CAP + 1);
        assert_eq!(capped.last().unwrap(), "... and 10 more line(s)");
    }

    /// End-to-end against real tools when the machine has them; silently
    /// passes (with a stderr note) where it doesn't, so CI without
    /// ruff/mypy stays green without lying about coverage.
    #[test]
    fn end_to_end_reports_real_ruff_and_mypy_findings() {
        if Command::new("ruff").arg("--version").output().is_err()
            || Command::new("mypy").arg("--version").output().is_err()
        {
            eprintln!("skipping: ruff/mypy not on PATH");
            return;
        }
        let dir = temp_project();
        std::fs::write(
            dir.path().join("pyproject.toml"),
            "[tool.ruff]\n[tool.mypy]\nignore_missing_imports = true\n",
        )
        .unwrap();
        std::fs::create_dir(dir.path().join("pkg")).unwrap();
        std::fs::write(dir.path().join("pkg/__init__.py"), "").unwrap();
        // One unused import (ruff F401) and one type error (mypy).
        std::fs::write(
            dir.path().join("pkg/bad.py"),
            "import os\n\ndef f(x: int) -> str:\n    return x\n",
        )
        .unwrap();

        let ruff = run_ruff(dir.path());
        assert_eq!(ruff.status, "issues", "{:?}", ruff.detail);
        assert!(ruff.issues >= 1);

        let mypy = run_mypy(dir.path());
        assert_eq!(mypy.status, "issues", "{:?}", mypy.detail);
        assert!(mypy.issues >= 1);
        assert!(
            mypy.detail.iter().any(|l| l.contains("error:")),
            "{:?}",
            mypy.detail
        );
    }
}
