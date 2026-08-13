//! `nitro init`: make a project nitro-ready in one command.
//!
//! There is deliberately almost nothing to do. The daemon carries its own
//! Python worker (see `nitrod::worker`'s `EMBEDDED_WORKER_FILES`), so "install"
//! is the two Rust binaries and nothing else -- no pip step, no config file,
//! no per-project setup. What's left for `init` is the one integration that
//! can't be implicit: registering the Claude Code hook that reroutes an
//! agent's habitual `pytest` invocations through `nitro run`. Everything init
//! does is idempotent -- running it twice changes nothing the second time.

use anyhow::{Context, Result};
use std::path::Path;

/// The PreToolUse hook script, baked in from `hooks/pretooluse-pytest.sh` so
/// `init` works from an installed binary with no checkout anywhere near it.
const HOOK_SCRIPT: &str = include_str!("../../../hooks/pretooluse-pytest.sh");
const HOOK_RELATIVE_PATH: &str = ".claude/hooks/nitro-pretooluse.sh";

pub fn run(project_path: &Path) -> Result<()> {
    // Sanity, not gatekeeping: nitro needs a git repo (change detection asks
    // git) and pytest (the worker drives it). Say so now, in plain words,
    // rather than letting the first `nitro run` fail with something colder.
    if !project_path.join(".git").exists() {
        println!("note: this directory is not a git repository -- nitro's change detection needs one (git init)");
    }
    match nitrod::worker::detect_worker_kind(project_path) {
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
    }

    let hook_path = project_path.join(HOOK_RELATIVE_PATH);
    std::fs::create_dir_all(hook_path.parent().expect("constant path has a parent"))
        .context("could not create .claude/hooks/")?;
    std::fs::write(&hook_path, HOOK_SCRIPT).context("could not write the hook script")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&hook_path, std::fs::Permissions::from_mode(0o755))
            .context("could not mark the hook script executable")?;
    }

    register_hook(&project_path.join(".claude/settings.json"))?;
    ensure_gitignored(project_path)?;

    println!("nitro is set up:");
    println!("  - Claude Code hook installed ({HOOK_RELATIVE_PATH}): pytest invocations reroute to `nitro run`");
    println!("  - no other install steps -- the daemon carries its own test worker");
    println!(
        "run `nitro run` once now to establish the baseline (first run executes the whole suite)."
    );
    Ok(())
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

    std::fs::write(settings_path, serde_json::to_string_pretty(&settings)?)
        .context("could not write .claude/settings.json")?;
    Ok(())
}
