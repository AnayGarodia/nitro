// Two ways of answering "what changed?", for two different questions.
//
// `changed_files` answers "what changed since this specific git ref?" -- the
// question `nitro run --base-ref <ref>` asks, and the one the correctness
// validation harness (bench/correctness) and CI-style usage need. It is
// git's notion of change, and it must stay exactly that.
//
// `hash_working_tree` + `changed_files_since_hashes` answer "what changed
// since NITRO itself last ran?" -- the question a plain `nitro run` (no
// `--base-ref`) needs. Git cannot answer that one: `git diff` with no ref
// compares the working tree against the index, and the index does not move
// forward without a commit. An AI coding agent runs many `nitro run`s across
// a session with no commits between them, so the git-diff answer is a set
// that only ever grows -- every invocation re-reports every file every
// earlier invocation in the session touched. That made nitro select more and
// more tests as a session went on, which is exactly how it ended up
// benchmarking slower than pytest-testmon (which avoids the problem by
// tracking its own per-file fingerprints instead of asking git). Nitro now
// tracks its own fingerprints too, persisted in the `DependencyGraph`.

use anyhow::{bail, Context};
use std::collections::HashMap;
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

/// Path components whose contents are never project source, only machine-generated
/// churn -- and churn that would be actively destructive to include here.
///
/// `.nitro` is the load-bearing one: the daemon rewrites `.nitro/graph.json` after
/// every single run and keeps `.nitro/nitrod.sock` alive in there. If a project
/// doesn't happen to gitignore `.nitro`, including it would mean nitro's own state
/// file changed since nitro's own last run, every run, forever -- a file no test
/// has coverage for, so it would trip the unknown-file safety fallback and run the
/// entire suite on every invocation. That is strictly worse than the growth bug
/// this whole module exists to fix.
///
/// `__pycache__` and `.pytest_cache` are the same shape of problem from pytest's
/// side (pytest rewrites its cache on every run). They are almost always
/// gitignored -- and `--exclude-standard` below already drops them when they are --
/// so this is belt-and-braces for projects that don't. Excluding them cannot cause
/// under-selection in practice: they are derived artifacts that only ever change
/// as a consequence of a source file changing, and that source file is itself
/// scanned.
const NEVER_SCANNED_COMPONENTS: &[&str] = &[".git", ".nitro", "__pycache__", ".pytest_cache"];

fn is_never_scanned(rel_path: &str) -> bool {
    rel_path.split('/').any(|component| NEVER_SCANNED_COMPONENTS.contains(&component))
}

/// Content hash of every candidate file in the working tree, keyed by the same
/// repo-relative path string the rest of nitro uses.
///
/// Candidates come from `git ls-files --cached --others --exclude-standard`, which
/// is deliberately WIDER than what `changed_files(repo, None)` sees today:
///
/// - `--cached` gives every tracked file, so ordinary modifications are covered.
/// - `--others --exclude-standard` gives untracked-but-not-ignored files, which
///   `git diff --name-only` does NOT report at all. Verified empirically: a
///   brand-new `.py` file that has never been `git add`ed is invisible to plain
///   `git diff --name-only`, so today nitro does not notice a newly written test
///   file until it is staged. Scanning it here closes that pre-existing gap.
/// - `--exclude-standard` honours `.gitignore`, so virtualenvs, build output and
///   caches stay out without nitro needing its own ignore rules.
///
/// Paths are relative to `repo_path` (git resolves `ls-files` relative to the
/// process's working directory), which is the same base the Python worker's
/// coverage data uses, since the worker runs with the project directory as its
/// CWD. So these keys line up with the graph's `known_files` without translation.
///
/// A file that is listed but cannot be hashed -- deleted between `ls-files` and
/// the read, a socket, a FIFO, a permissions error -- is simply left out of the
/// map rather than aborting the scan. Leaving it out is the safe direction: if
/// nitro had recorded a hash for it before, its absence reads as "changed" in
/// `changed_files_since_hashes`.
pub fn hash_working_tree(repo_path: &Path) -> anyhow::Result<HashMap<String, String>> {
    let output = Command::new("git")
        .args(["ls-files", "-z", "--cached", "--others", "--exclude-standard"])
        .current_dir(repo_path)
        .output()
        .context("failed to run git ls-files -- is git installed and is this a git repository?")?;

    if !output.status.success() {
        bail!("git ls-files exited with {}: {}", output.status, String::from_utf8_lossy(&output.stderr));
    }

    let mut hashes = HashMap::new();
    // `-z` means NUL-separated and, crucially, unquoted -- git's default output
    // would C-escape any path with unusual characters in it, which would produce
    // a path string that doesn't match anything on disk or in the graph.
    for raw in output.stdout.split(|byte| *byte == 0) {
        if raw.is_empty() {
            continue;
        }
        let rel = String::from_utf8_lossy(raw).into_owned();
        if is_never_scanned(&rel) {
            continue;
        }
        let absolute = repo_path.join(&rel);
        // `symlink_metadata`, not `metadata`: a symlink must not be followed here.
        // Following one would hash the target's contents, and a dangling or
        // directory-pointing link would either error or hang the scan.
        let file_type = match std::fs::symlink_metadata(&absolute) {
            Ok(meta) => meta.file_type(),
            Err(_) => continue, // listed by --cached but gone from disk (a deletion)
        };
        if file_type.is_symlink() {
            // Git stores a symlink AS its target path, so that path is the content
            // whose change matters. Hashing it keeps parity with what `git diff`
            // would report for a retargeted link.
            if let Ok(target) = std::fs::read_link(&absolute) {
                hashes.insert(rel, hash_bytes(target.to_string_lossy().as_bytes()));
            }
            continue;
        }
        if !file_type.is_file() {
            continue; // directories (submodules), sockets, FIFOs, devices
        }
        if let Ok(bytes) = std::fs::read(&absolute) {
            hashes.insert(rel, hash_bytes(&bytes));
        }
    }
    Ok(hashes)
}

/// BLAKE3. The property that matters is that two different file contents must
/// never hash equal, because a collision here reads as "unchanged" and silently
/// drops a file from selection -- the exact class of under-selection this crate
/// exists to prevent. That argues for a hash with a real collision-resistance
/// claim rather than a fast checksum, and BLAKE3 gives a 256-bit cryptographic
/// digest while still running faster than SHA-256 (and than most non-cryptographic
/// 64-bit hashes at file-sized inputs) thanks to its SIMD tree structure. It is a
/// widely used, independently reviewed construction, which is the other half of
/// the brief's requirement -- nothing custom is being rolled here.
fn hash_bytes(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex().to_string()
}

/// Files whose content differs from what nitro recorded at the end of its own last
/// run. This is the no-`--base-ref` replacement for `changed_files(repo, None)`.
///
/// SAFETY: a file present in `current` with NO entry in `previous` counts as
/// changed. That is not an oversight, it is the point -- a file nitro has never
/// hashed before (a brand-new file, or every file on the very first run in a
/// project with no `.nitro/graph.json` yet) is a file nitro knows nothing about,
/// and `DependencyGraph::impacted_tests` must get the chance to see it and trip
/// its unknown-file fallback. Requiring a baseline before a file could be flagged
/// would silently suppress that fallback, which is the one failure mode this whole
/// selection path is built to make impossible.
///
/// A file in `previous` but missing from `current` (deleted, or newly ignored)
/// also counts as changed, for the same reason: its disappearance is a real change
/// to the tree that its covering tests should be re-run for.
pub fn changed_files_since_hashes(previous: &HashMap<String, String>, current: &HashMap<String, String>) -> Vec<String> {
    let mut changed: Vec<String> = Vec::new();
    for (path, hash) in current {
        match previous.get(path) {
            Some(recorded) if recorded == hash => {}
            _ => changed.push(path.clone()),
        }
    }
    for path in previous.keys() {
        if !current.contains_key(path) {
            changed.push(path.clone());
        }
    }
    changed.sort();
    changed.dedup();
    changed
}
