//! `nitro init`: make a project nitro-ready in one command.
//!
//! There is deliberately almost nothing to do. The daemon carries its own
//! workers (Python and vitest -- see `nitrod::worker`'s
//! `EMBEDDED_WORKER_FILES`), so "install" is the two Rust binaries and nothing
//! else -- no pip step, no config file, no per-project setup. What's left for
//! `init` is the integrations that can't be implicit: the Claude Code hook
//! that reroutes an agent's habitual pytest/vitest invocations through
//! `nitro run`, a `## nitro` section in the project's CLAUDE.md so agents
//! learn the commands up front, and `.nitro/` in .gitignore. Everything init
//! does is idempotent -- running it twice changes nothing the second time.

use anyhow::{Context, Result};
use std::path::Path;

/// The PreToolUse hook script, baked in from `hooks/pretooluse-pytest.sh` so
/// `init` works from an installed binary with no checkout anywhere near it.
const HOOK_SCRIPT: &str = include_str!("../../../hooks/pretooluse-pytest.sh");
const HOOK_RELATIVE_PATH: &str = ".claude/hooks/nitro-pretooluse.sh";
const NEWS_HOOK_SCRIPT: &str = include_str!("../../../hooks/userpromptsubmit-nitro-news.sh");
const NEWS_HOOK_RELATIVE_PATH: &str = ".claude/hooks/nitro-news.sh";

pub fn run(project_path: &Path) -> Result<()> {
    // Sanity, not gatekeeping: nitro needs a git repo (change detection asks
    // git) and pytest (the worker drives it). Say so now, in plain words,
    // rather than letting the first `nitro run` fail with something colder.
    let in_git_worktree = std::process::Command::new("git")
        .args(["rev-parse", "--is-inside-work-tree"])
        .current_dir(project_path)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    if !in_git_worktree {
        // `rev-parse`, not a `.git` existence check: a monorepo subdirectory
        // has no `.git` of its own and is still a perfectly good place to
        // run nitro (user report: init said "not a git repository" from
        // anywhere below the repo root).
        println!("note: this directory is not inside a git repository -- nitro's change detection needs one (git init)");
    }
    let worker_kind = nitrod::worker::detect_worker_kind(project_path);
    match worker_kind {
        nitrod::worker::WorkerKind::Python => {
            let pytest_present = std::process::Command::new("python3")
                .args(["-c", "import pytest"])
                .current_dir(project_path)
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false);
            if !pytest_present {
                println!("note: `python3 -c 'import pytest'` failed here -- install pytest in this project's environment before running tests");
            }
        }
        nitrod::worker::WorkerKind::Vitest => {
            println!("detected a vitest project (JS/TS)");
            if !project_path.join("node_modules").exists() {
                println!("note: node_modules is missing -- run your package manager's install before running tests");
            }
        }
        nitrod::worker::WorkerKind::Jest => {
            println!("detected a jest project (JS/TS)");
            if !project_path.join("node_modules").exists() {
                println!("note: node_modules is missing -- run your package manager's install before running tests");
            }
        }
        nitrod::worker::WorkerKind::Go => {
            println!("detected a Go module (go test, package-level selection)");
            let go_present = std::process::Command::new("go")
                .arg("version")
                .current_dir(project_path)
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false);
            if !go_present {
                println!("note: `go version` failed here -- the go toolchain must be on PATH before running tests");
            }
        }
    }

    for (relative, script) in [
        (HOOK_RELATIVE_PATH, HOOK_SCRIPT),
        (NEWS_HOOK_RELATIVE_PATH, NEWS_HOOK_SCRIPT),
    ] {
        let hook_path = project_path.join(relative);
        std::fs::create_dir_all(hook_path.parent().expect("constant path has a parent"))
            .context("could not create .claude/hooks/")?;
        std::fs::write(&hook_path, script).context("could not write the hook script")?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&hook_path, std::fs::Permissions::from_mode(0o755))
                .context("could not mark the hook script executable")?;
        }
    }

    register_hook(&project_path.join(".claude/settings.json"))?;
    ensure_gitignored(project_path)?;
    let wrote_claude_md = ensure_claude_md(project_path, worker_kind)?;

    println!("nitro is set up:");
    println!("  - Claude Code hook installed ({HOOK_RELATIVE_PATH}): pytest/vitest invocations reroute to `nitro run`");
    if wrote_claude_md {
        println!("  - CLAUDE.md updated: agents learn nitro's commands up front, not from a deny");
    }
    println!("  - no other install steps -- the daemon carries its own test worker");
    println!(
        "run `nitro run` once now to establish the baseline (first run executes the whole suite)."
    );
    Ok(())
}

/// The discoverability block `nitro init` puts into the project's CLAUDE.md.
/// The headless feedback sessions showed the hook's deny message was the ONLY
/// way an agent ever learned `--all`, `impact`, or `--base-ref` existed --
/// "nothing upfront told me this repo had a custom runner." This is the
/// upfront half: agents read CLAUDE.md before their first command.
const CLAUDE_MD_MARKER: &str = "## nitro";
const CLAUDE_MD_COMMON_HEAD: &str = "\
## nitro

Run tests with `nitro run` (never pytest/vitest directly) -- it keeps a warm
test worker and runs only the tests impacted by your changes.

- `nitro run` -- tests impacted by your current diff
";
/// The subset line differs per runtime: `-k`/`-x` are pytest flags the vitest
/// worker rejects, and a CLAUDE.md that advertises them in a vitest project
/// would send every agent's first targeted run into an error.
const CLAUDE_MD_SUBSET_PYTHON: &str = "\
- `nitro run <paths> [-k EXPR] [-x]` -- exactly your chosen subset, warm
- `nitro check` -- the project's own ruff + mypy (mypy via warm dmypy), one verdict
";
const CLAUDE_MD_SUBSET_VITEST: &str =
    "- `nitro run <test files>` -- exactly your chosen files, warm\n";
const CLAUDE_MD_SUBSET_GO: &str =
    "- `nitro run <package dirs>` -- exactly your chosen packages, warm\n";
const CLAUDE_MD_COMMON_TAIL: &str = "\
- `nitro verify` -- THE post-edit call: impacted tests + configured checkers concurrently, one verdict
- `nitro run --all` -- full-suite confirmation run (feeds the trust ledger)
- `nitro run --base-ref <ref>` -- impact vs a git ref instead of the last run
- `nitro impact` -- preview what would run, without running (add `--json` for detail)
- `nitro run --json` -- structured output; failures always include full detail
";

/// Appends the block above to CLAUDE.md (creating the file if absent), unless
/// a `## nitro` section is already there -- idempotent like everything else
/// here. Returns whether it wrote anything. Never rewrites existing content:
/// CLAUDE.md is the user's file, nitro only ever appends its own section.
fn ensure_claude_md(project_path: &Path, kind: nitrod::worker::WorkerKind) -> Result<bool> {
    let path = project_path.join("CLAUDE.md");
    let existing = std::fs::read_to_string(&path).unwrap_or_default();
    if existing.contains(CLAUDE_MD_MARKER) {
        return Ok(false);
    }
    let subset_line = match kind {
        nitrod::worker::WorkerKind::Python => CLAUDE_MD_SUBSET_PYTHON,
        // jest and vitest share the block: both take file targets, neither
        // takes pytest's -k/-x.
        nitrod::worker::WorkerKind::Vitest | nitrod::worker::WorkerKind::Jest => {
            CLAUDE_MD_SUBSET_VITEST
        }
        nitrod::worker::WorkerKind::Go => CLAUDE_MD_SUBSET_GO,
    };
    let mut content = existing;
    if !content.is_empty() && !content.ends_with("\n\n") {
        if !content.ends_with('\n') {
            content.push('\n');
        }
        content.push('\n');
    }
    content.push_str(CLAUDE_MD_COMMON_HEAD);
    content.push_str(subset_line);
    content.push_str(CLAUDE_MD_COMMON_TAIL);
    std::fs::write(&path, content).context("could not update CLAUDE.md")?;
    Ok(true)
}

/// Appends `.nitro/` to the project's .gitignore unless some line already
/// covers it. The daemon materializes its embedded worker (plus graph.json and
/// the socket) under `.nitro/`, and a first run that dirties the user's `git
/// status` with tool internals is exactly the wrong first impression.
fn ensure_gitignored(project_path: &Path) -> Result<()> {
    let path = project_path.join(".gitignore");
    let existing = std::fs::read_to_string(&path).unwrap_or_default();
    let covered = existing
        .lines()
        .map(|l| l.trim().trim_end_matches('/'))
        .any(|l| l == ".nitro" || l == "/.nitro");
    if covered {
        return Ok(());
    }
    let mut updated = existing;
    if !updated.is_empty() && !updated.ends_with('\n') {
        updated.push('\n');
    }
    updated.push_str(".nitro/\n");
    std::fs::write(&path, updated).context("could not update .gitignore")?;
    Ok(())
}

/// Adds the PreToolUse entry to `.claude/settings.json`, creating the file if
/// absent and leaving every unrelated setting untouched. Idempotent: an entry
/// whose command mentions our script name is treated as already-installed.
fn register_hook(settings_path: &Path) -> Result<()> {
    let mut settings: serde_json::Value = match std::fs::read_to_string(settings_path) {
        Ok(text) => serde_json::from_str(&text).with_context(|| {
            format!(
                "{} exists but is not valid JSON -- fix or remove it, then re-run `nitro init`",
                settings_path.display()
            )
        })?,
        Err(_) => serde_json::json!({}),
    };

    let pre_tool_use = settings
        .as_object_mut()
        .context(".claude/settings.json must be a JSON object at the top level")?
        .entry("hooks")
        .or_insert_with(|| serde_json::json!({}))
        .as_object_mut()
        .context("the \"hooks\" key in .claude/settings.json must be an object")?
        .entry("PreToolUse")
        .or_insert_with(|| serde_json::json!([]));
    let entries = pre_tool_use
        .as_array_mut()
        .context("\"hooks.PreToolUse\" in .claude/settings.json must be an array")?;

    let already_installed = entries
        .iter()
        .any(|entry| entry.to_string().contains("nitro-pretooluse"));
    if !already_installed {
        entries.push(serde_json::json!({
            "matcher": "Bash",
            "hooks": [{ "type": "command", "command": HOOK_RELATIVE_PATH }]
        }));
    }

    // The ambient-push hook (see hooks/userpromptsubmit-nitro-news.sh):
    // injects "your last edit broke test X" into the agent's next prompt
    // when a background pre-run found new failures. Same idempotency rule.
    let user_prompt_submit = settings
        .as_object_mut()
        .context(".claude/settings.json must be a JSON object at the top level")?
        .get_mut("hooks")
        .and_then(|h| h.as_object_mut())
        .context("the \"hooks\" key in .claude/settings.json must be an object")?
        .entry("UserPromptSubmit")
        .or_insert_with(|| serde_json::json!([]));
    let entries = user_prompt_submit
        .as_array_mut()
        .context("\"hooks.UserPromptSubmit\" in .claude/settings.json must be an array")?;
    let already_installed = entries
        .iter()
        .any(|entry| entry.to_string().contains("nitro-news"));
    if !already_installed {
        entries.push(serde_json::json!({
            "hooks": [{ "type": "command", "command": NEWS_HOOK_RELATIVE_PATH }]
        }));
    }

    std::fs::write(settings_path, serde_json::to_string_pretty(&settings)?)
        .context("could not write .claude/settings.json")?;
    Ok(())
}

#[cfg(test)]
mod claude_md_tests {
    use super::*;

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("nitro-init-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn creates_claude_md_when_absent() {
        let dir = temp_dir("create");
        assert!(ensure_claude_md(&dir, nitrod::worker::WorkerKind::Python).unwrap());
        let content = std::fs::read_to_string(dir.join("CLAUDE.md")).unwrap();
        assert!(content.starts_with("## nitro"), "{content}");
        assert!(content.contains("nitro impact"), "{content}");
    }

    #[test]
    fn appends_without_touching_existing_content_and_is_idempotent() {
        let dir = temp_dir("append");
        std::fs::write(dir.join("CLAUDE.md"), "# My project\n\nRules here.\n").unwrap();
        assert!(ensure_claude_md(&dir, nitrod::worker::WorkerKind::Python).unwrap());
        let after_first = std::fs::read_to_string(dir.join("CLAUDE.md")).unwrap();
        assert!(
            after_first.starts_with("# My project\n\nRules here.\n"),
            "{after_first}"
        );
        assert!(after_first.contains("## nitro"), "{after_first}");

        assert!(
            !ensure_claude_md(&dir, nitrod::worker::WorkerKind::Python).unwrap(),
            "second run must be a no-op"
        );
        let after_second = std::fs::read_to_string(dir.join("CLAUDE.md")).unwrap();
        assert_eq!(after_first, after_second);
    }
}
