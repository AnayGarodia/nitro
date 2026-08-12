use anyhow::{bail, Context};
use std::path::Path;
use std::process::Command;

/// Shells out to `git diff` rather than linking libgit2 -- git is already installed
/// on essentially every machine this tool's audience runs on, and this avoids an
/// extra native-linked dependency for a project whose whole pitch is being fast and
/// frictionless to build and install.
pub fn changed_files(repo_path: &Path, base_ref: Option<&str>) -> anyhow::Result<Vec<String>> {
    if let Some(base) = base_ref {
        if base.starts_with('-') {
            bail!("base_ref cannot start with '-' to prevent argument injection into git command");
        }
    }

    let mut args = vec!["diff", "--name-only"];
    if let Some(base) = base_ref {
        args.push(base);
    }

    let output = Command::new("git")
        .args(&args)
        .current_dir(repo_path)
        .output()
        .context("failed to run git diff -- is git installed and is this a git repository?")?;

    if !output.status.success() {
        bail!("git diff exited with {}: {}", output.status, String::from_utf8_lossy(&output.stderr));
    }

    let files = String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(|line| line.trim().to_string())
        .filter(|line| !line.is_empty())
        .collect();
    Ok(files)
}
