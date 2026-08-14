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

use crate::pyblocks::{self, FileBlocks};
use anyhow::{bail, Context};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;

/// Content-addressed memo for `pyblocks::analyze`, shared across scans.
///
/// The scan re-reads and re-hashes every file each invocation (that is what
/// makes change detection trustworthy), but re-PARSING every unchanged Python
/// file too was most of a measured ~70ms no-op invocation on click. The key is
/// the file's own BLAKE3 content hash, so a hit can never serve blocks for
/// different bytes than the ones just read -- correctness is carried by the
/// key, not by any invalidation logic. Bounded by wholesale clearing at a size
/// far above any real working set (a long-lived daemon serving many projects
/// accumulates one entry per distinct file content it has ever seen).
static BLOCK_MEMO: Mutex<Option<HashMap<String, FileBlocks>>> = Mutex::new(None);
const BLOCK_MEMO_MAX_ENTRIES: usize = 50_000;

fn analyze_memoized(content_hash: &str, bytes: &[u8]) -> Option<FileBlocks> {
    let mut guard = match BLOCK_MEMO.lock() {
        Ok(guard) => guard,
        // A poisoned lock means a panic mid-insert on some other thread; the
        // memo is only a cache, so skip it rather than propagate.
        Err(_) => return pyblocks::analyze(bytes),
    };
    let memo = guard.get_or_insert_with(HashMap::new);
    if let Some(blocks) = memo.get(content_hash) {
        return Some(blocks.clone());
    }
    let blocks = pyblocks::analyze(bytes)?;
    if memo.len() >= BLOCK_MEMO_MAX_ENTRIES {
        memo.clear();
    }
    memo.insert(content_hash.to_string(), blocks.clone());
    Some(blocks)
}

/// One pass over the working tree, producing both answers nitro needs about it.
///
/// They come from ONE read of each file on purpose. The block structure has to
/// describe the same bytes the content hash does -- an agent editing a file
/// between two separate reads would otherwise let nitro record a test's
/// dependency on blocks the test never ran against, and a dependency recorded
/// from content that never ran is exactly how a test stops being selected when it
/// should be.
#[derive(Debug, Clone, Default)]
pub struct WorkingTreeScan {
    /// Path -> content hash. Unchanged in meaning and in use: this is still the
    /// cheap first-pass filter for "did this file change at all", and still the
    /// only thing the result cache fingerprints over.
    pub hashes: HashMap<String, String>,
    /// Path -> its top-level block structure, for the Python files that could be
    /// scanned confidently. A file missing from here (not Python, unreadable,
    /// unparseable -- see `pyblocks::analyze`) simply has no block data, and every
    /// test covering it is selected whenever it changes, exactly as before.
    pub blocks: HashMap<String, FileBlocks>,
}

/// Stat-validated hash reuse across scans -- git's own index trick. A file
/// whose (size, nanosecond mtime) match a cached entry keeps its cached hash
/// without being read; anything else is read and hashed exactly as before.
///
/// The racy-clean guard is what makes this safe rather than fast-and-wrong:
/// an entry is only ever trusted when the file's mtime is STRICTLY OLDER
/// than the instant the entry was recorded. A file modified in the same
/// instant it was hashed (or on a filesystem with coarse mtime granularity)
/// is never trusted and gets re-read every scan -- the failure mode of a
/// coarse clock is wasted hashing, never a missed edit. This is git's own
/// rule, with git's own residual hole: content replaced with SAME size and a
/// deliberately back-dated mtime (utime pinning) is invisible to any
/// stat-based check, ours and git's alike. Real editors and agent tools
/// never do that; `NITRO_STAT_CACHE=off` exists for anyone whose tooling
/// does.
#[derive(Debug, Default)]
pub struct ScanCache {
    entries: HashMap<PathBuf, ScanCacheEntry>,
}

#[derive(Debug)]
struct ScanCacheEntry {
    size: u64,
    mtime: std::time::SystemTime,
    hash: String,
    recorded_at: std::time::SystemTime,
}

impl ScanCache {
    fn lookup(&self, absolute: &Path, meta: &std::fs::Metadata) -> Option<&str> {
        if std::env::var("NITRO_STAT_CACHE").as_deref() == Ok("off") {
            return None;
        }
        let entry = self.entries.get(absolute)?;
        let mtime = meta.modified().ok()?;
        if entry.size == meta.len() && entry.mtime == mtime && entry.mtime < entry.recorded_at {
            Some(&entry.hash)
        } else {
            None
        }
    }

    fn record(&mut self, absolute: PathBuf, meta: &std::fs::Metadata, hash: String) {
        let Ok(mtime) = meta.modified() else { return };
        self.entries.insert(
            absolute,
            ScanCacheEntry {
                size: meta.len(),
                mtime,
                hash,
                // Taken AFTER the read completed: the entry is trusted later
                // only if the file's mtime is strictly before this instant,
                // so a write landing during or right after our read (same
                // observable mtime) can never be served from cache.
                recorded_at: std::time::SystemTime::now(),
            },
        );
    }
}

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
        bail!(
            "git diff exited with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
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
/// `node_modules` joins the list for the vitest worker's sake: it is the same
/// derived-artifact shape (a dependency install only changes because a
/// scanned manifest changed), it is near-universally gitignored, and an npm
/// install mid-session must not read as ten thousand changed files.
/// The test-tool artifacts (`.testmondata`, `.coverage*`, `.hypothesis`,
/// `.mypy_cache`, `.ruff_cache`, `.tox`) are the same derived-churn shape
/// found the hard way: pytest-testmon rewrites `.testmondata` on every run,
/// the file is rarely gitignored, and one testmon invocation in the same
/// tree made EVERY following nitro run fall back to the full suite ("no
/// coverage data for .testmondata; running all 1978 known tests") --
/// reproduced live on click, and it silently handicapped a whole benchmark
/// fleet before being caught. None of these can alter a test's outcome;
/// they only ever change because a tool ran.
const NEVER_SCANNED_COMPONENTS: &[&str] = &[
    ".git",
    ".nitro",
    "__pycache__",
    ".pytest_cache",
    "node_modules",
    ".hypothesis",
    ".mypy_cache",
    ".ruff_cache",
    ".tox",
];

fn is_never_scanned(rel_path: &str) -> bool {
    rel_path.split('/').any(|component| {
        NEVER_SCANNED_COMPONENTS.contains(&component)
            // `.coverage` plus its parallel-mode variants (`.coverage.host.pid.rand`),
            // which no fixed list can enumerate.
            || component.starts_with(".coverage")
            // `.testmondata` plus its sqlite WAL siblings (`.testmondata-shm`,
            // `.testmondata-wal`), which an exact-name entry missed: with the
            // WAL files present (testmon interrupted mid-write, or simply a
            // WAL-mode database), every nitro run fell back to the full suite
            // AND -- worse -- a blind evaluation caught the fallback labeling
            // 16 brand-new failures "(already failing before this change)".
            || component.starts_with(".testmondata")
    })
}

/// Recursion limit for nested submodules. Nesting more than a level or two is
/// vanishingly rare and nothing legitimate approaches ten, so this exists only so
/// that a pathological or cyclic checkout cannot spin the scan forever. Hitting it
/// records the unscannable marker rather than skipping the entry, so the gitlink
/// still participates in change detection.
const MAX_GITLINK_DEPTH: usize = 10;

/// Recorded for a gitlink whose contents could not be scanned -- an uninitialized
/// submodule (the directory exists but was never `git submodule update`d), or one
/// nested past `MAX_GITLINK_DEPTH`. Recording a stable marker rather than skipping
/// the entry means the transitions still register as changes: initializing a
/// submodule replaces this marker with real per-file entries, and deinitializing one
/// does the reverse, and both read as changed.
const GITLINK_UNSCANNABLE_MARKER: &[u8] = b"nitro:gitlink:unscannable";

/// The repository root, and the project directory's path relative to it (with a
/// trailing slash, empty when the project directory IS the root).
///
/// The scan is anchored at the ROOT rather than at the project directory because
/// `git diff --name-only` -- the mechanism this replaces -- reported changes across
/// the whole repository, and the brief requires the replacement to detect at least
/// everything the old one did. A `git ls-files` run inside a subdirectory lists only
/// that subdirectory, so anchoring there would make an edit anywhere else in the
/// repository invisible. See `project_relative_key` for how the two path spaces are
/// kept apart afterwards.
fn repo_root_and_prefix(repo_path: &Path) -> anyhow::Result<(PathBuf, String)> {
    let output = Command::new("git")
        .args(["rev-parse", "--show-toplevel", "--show-prefix"])
        .current_dir(repo_path)
        .output()
        .context("failed to run git rev-parse -- is git installed and is this a git repository?")?;

    if !output.status.success() {
        bail!(
            "git rev-parse exited with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
    }

    // Deliberately `split('\n')` rather than `lines()`: at the repository root the
    // prefix is an EMPTY line, and anything that skips or collapses empty lines
    // would hand back whatever came after it instead of the empty prefix.
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut parts = stdout.split('\n');
    let root = parts
        .next()
        .unwrap_or("")
        .trim_end_matches('\r')
        .to_string();
    let prefix = parts
        .next()
        .unwrap_or("")
        .trim_end_matches('\r')
        .to_string();

    if root.is_empty() {
        bail!(
            "git rev-parse reported no repository root for {}",
            repo_path.display()
        );
    }
    Ok((PathBuf::from(root), prefix))
}

/// Re-keys a repository-root-relative path into the path space the rest of nitro
/// uses -- which is "relative to the project directory", because that is what the
/// Python worker's coverage data uses (it runs with the project directory as its
/// CWD, and `_relativize` makes covered paths relative to that).
///
/// A file INSIDE the project directory therefore gets a key that lines up with
/// `known_files`, so it can be selected against normally.
///
/// A file elsewhere in the repository gets a `../`-prefixed key. That key is
/// deliberately one that `known_files` can never contain: the worker's
/// `_relativize` leaves any path outside its CWD ABSOLUTE, so a covered file
/// outside the project directory appears in the graph as `/abs/path`, never as
/// `../path`. So an out-of-project edit always reads as an unknown changed file and
/// trips `impacted_tests`'s safety fallback -- which is exactly what the old
/// repository-wide `git diff` did, and what would otherwise have been lost by
/// scoping the scan to the project directory. The distinct key space also rules out
/// the alternative hazard: a bare root-relative key could collide with a real
/// project-relative one (repo-root `app.py` vs project `backend/app.py`), and one
/// file would silently displace the other in the map.
fn project_relative_key(root_relative: &str, prefix: &str) -> String {
    if prefix.is_empty() {
        return root_relative.to_string();
    }
    // The prefix carries a trailing slash, which is what stops `backend/` from
    // matching a sibling directory named `backend2/`.
    if let Some(inside) = root_relative.strip_prefix(prefix) {
        return inside.to_string();
    }
    let depth = prefix
        .split('/')
        .filter(|component| !component.is_empty())
        .count();
    format!("{}{}", "../".repeat(depth), root_relative)
}

/// Hashes one git working tree into `out`, keyed by `path_prefix` + the path git
/// reports. Recurses into submodules; see `scan_gitlink`.
fn scan_git_tree(
    dir: &Path,
    path_prefix: &str,
    depth: usize,
    out: &mut WorkingTreeScan,
    cache: &mut ScanCache,
) -> anyhow::Result<()> {
    let output = Command::new("git")
        .args([
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
        ])
        .current_dir(dir)
        .output()
        .context("failed to run git ls-files -- is git installed and is this a git repository?")?;

    if !output.status.success() {
        bail!(
            "git ls-files exited with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
    }

    // `-z` means NUL-separated and, crucially, unquoted -- git's default output
    // would C-escape any path with unusual characters in it, which would produce
    // a path string that doesn't match anything on disk or in the graph.
    for raw in output.stdout.split(|byte| *byte == 0) {
        if raw.is_empty() {
            continue;
        }
        let listed = String::from_utf8_lossy(raw);
        let path = format!("{path_prefix}{listed}");
        // Checked against the full repository-root-relative path, so that in a
        // monorepo a SIBLING project's `.nitro` is excluded too -- its daemon
        // rewrites `graph.json` after every run, and letting that through would
        // trip this project's unknown-file fallback on every invocation.
        if is_never_scanned(&path) {
            continue;
        }
        let absolute = dir.join(listed.as_ref());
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
                out.hashes
                    .insert(path, hash_bytes(target.to_string_lossy().as_bytes()));
            }
            continue;
        }
        if file_type.is_file() {
            // Stat-validated reuse (see `ScanCache`): an unchanged file skips
            // the read, the hash, AND the block analysis. Skipping blocks is
            // safe because every downstream consumer reads blocks only for
            // CHANGED files (selection's `available`, preamble/region
            // recording is Some-gated) -- an unchanged file's existing graph
            // records already describe this exact content.
            if let Ok(meta) = std::fs::symlink_metadata(&absolute) {
                if let Some(hash) = cache.lookup(&absolute, &meta) {
                    out.hashes.insert(path, hash.to_string());
                    continue;
                }
                if let Ok(bytes) = std::fs::read(&absolute) {
                    // Block structure comes off the SAME bytes the hash does -- see
                    // `WorkingTreeScan`. A file that cannot be scanned confidently is
                    // simply left out of `blocks`, which reads downstream as "no
                    // block data" and keeps the old whole-file behavior for it.
                    let hash = hash_bytes(&bytes);
                    if pyblocks::is_python_path(&path) {
                        if let Some(blocks) = analyze_memoized(&hash, &bytes) {
                            out.blocks.insert(path.clone(), blocks);
                        }
                    }
                    // Re-stat AFTER the read: recording the pre-read metadata
                    // would let a write that landed mid-read be cached under
                    // the new mtime with the old bytes' hash.
                    if let Ok(after) = std::fs::symlink_metadata(&absolute) {
                        cache.record(absolute.clone(), &after, hash.clone());
                    }
                    out.hashes.insert(path, hash);
                }
            }
            continue;
        }
        if file_type.is_dir() {
            // git lists a submodule as a single directory entry (a gitlink), never
            // as its contents.
            scan_gitlink(&absolute, &path, depth, out, cache);
        }
        // Anything else -- sockets, FIFOs, devices -- is skipped, so an untracked
        // FIFO in the tree cannot hang the scan.
    }
    Ok(())
}

/// Hashes a submodule's contents, file by file, under `<gitlink path>/...` keys.
///
/// Recursing is what makes a submodule edit detectable AT ALL: `git ls-files` in the
/// outer repository reports the submodule as one gitlink path and never lists what
/// is inside it, and a gitlink is a directory on disk, so simply skipping
/// non-regular files left submodule source completely unhashed. Coverage, meanwhile,
/// records `vendor/lib.py` into `known_files` like any other file under the project
/// directory -- so editing submodule source produced zero changed files and its
/// covering tests were silently skipped.
///
/// The obvious cheaper fix -- hashing `git rev-parse HEAD` plus `git status
/// --porcelain` for the submodule -- does NOT hold. Porcelain output names files and
/// status codes, not contents: two successive edits to the same file inside the
/// submodule both render as ` M lib.py`, so the first edit is detected, its hash
/// recorded, and the SECOND edit reads as unchanged and is silently skipped. That is
/// the precise failure this module exists to prevent. Per-file hashes have no such
/// blind spot, and they additionally line up with the keys coverage records, so
/// submodule files get real selective runs rather than only a fallback.
fn scan_gitlink(
    absolute: &Path,
    path: &str,
    depth: usize,
    out: &mut WorkingTreeScan,
    cache: &mut ScanCache,
) {
    // An uninitialized submodule is an empty directory with no `.git` entry, and
    // `git ls-files` run inside one does NOT fail -- git walks UP to the outer
    // repository and exits 0 with unrelated output. Verified empirically. So the
    // guard has to be the presence of `.git` (a file for a real submodule, a
    // directory for an embedded repository -- existence is what matters, not type),
    // not a command failure that never comes.
    if depth >= MAX_GITLINK_DEPTH || !absolute.join(".git").exists() {
        out.hashes
            .insert(path.to_string(), hash_bytes(GITLINK_UNSCANNABLE_MARKER));
        return;
    }
    let mut nested = WorkingTreeScan::default();
    match scan_git_tree(absolute, &format!("{path}/"), depth + 1, &mut nested, cache) {
        Ok(()) => {
            out.hashes.extend(nested.hashes);
            out.blocks.extend(nested.blocks);
        }
        // A failure here must not abort the whole scan -- the outer repository's
        // files are still worth hashing. Recording the marker keeps the gitlink
        // present in the map so a later transition to a scannable state reads as a
        // change.
        Err(_) => {
            out.hashes
                .insert(path.to_string(), hash_bytes(GITLINK_UNSCANNABLE_MARKER));
        }
    }
}

/// Content hash of every candidate file in the repository -- plus the top-level
/// block structure of the Python ones -- keyed relative to `repo_path` (the
/// project directory), which is the path space the graph's `known_files` uses.
///
/// Candidates come from `git ls-files --cached --others --exclude-standard`, run at
/// the repository ROOT and recursing into submodules. That set is deliberately
/// WIDER than what `changed_files(repo, None)` sees:
///
/// - `--cached` gives every tracked file, so ordinary modifications are covered.
/// - `--others --exclude-standard` gives untracked-but-not-ignored files, which
///   `git diff --name-only` does NOT report at all. Verified empirically: a
///   brand-new `.py` file that has never been `git add`ed is invisible to plain
///   `git diff --name-only`, so before this nitro did not notice a newly written
///   test file until it was staged. Scanning it here closes that pre-existing gap.
/// - `--exclude-standard` honours `.gitignore`, so virtualenvs, build output and
///   caches stay out without nitro needing its own ignore rules. It does NOT filter
///   `--cached`, so a tracked file that happens to match an ignore rule is still
///   scanned.
/// - Anchoring at the repository root, not at `repo_path`, keeps the whole
///   repository in view when the project directory is a subdirectory of a larger
///   one -- `git diff` was repository-wide, and the replacement has to be too.
/// - Recursing into submodules keeps their source in view, which a gitlink entry
///   alone does not (see `scan_gitlink`).
///
/// A file that is listed but cannot be hashed -- deleted between `ls-files` and
/// the read, a socket, a FIFO, a permissions error -- is simply left out of the
/// map rather than aborting the scan. Leaving it out is the safe direction: if
/// nitro had recorded a hash for it before, its absence reads as "changed" in
/// `changed_files_since_hashes`.
pub fn scan_working_tree(repo_path: &Path) -> anyhow::Result<WorkingTreeScan> {
    scan_working_tree_cached(repo_path, &mut ScanCache::default())
}

/// `scan_working_tree` with a caller-held `ScanCache` (see its doc): the
/// daemon holds one per project so repeated scans re-hash only what changed.
/// A fresh/default cache reproduces the uncached behavior byte for byte.
pub fn scan_working_tree_cached(
    repo_path: &Path,
    cache: &mut ScanCache,
) -> anyhow::Result<WorkingTreeScan> {
    let (root, prefix) = repo_root_and_prefix(repo_path)?;

    let mut root_relative = WorkingTreeScan::default();
    scan_git_tree(&root, "", 0, &mut root_relative, cache)?;

    let mut scan = WorkingTreeScan {
        hashes: HashMap::with_capacity(root_relative.hashes.len()),
        blocks: HashMap::with_capacity(root_relative.blocks.len()),
    };
    for (path, hash) in root_relative.hashes {
        scan.hashes
            .insert(project_relative_key(&path, &prefix), hash);
    }
    for (path, blocks) in root_relative.blocks {
        scan.blocks
            .insert(project_relative_key(&path, &prefix), blocks);
    }
    Ok(scan)
}

/// One comparable token for a whole scanned tree: BLAKE3 over every
/// (path, content hash) pair in sorted order, NUL-separated so no two
/// distinct pair lists can concatenate to the same byte stream. Used by the
/// daemon's speculative pre-running to decide whether a stored result was
/// computed against exactly the tree a request is looking at.
pub fn tree_fingerprint(hashes: &HashMap<String, String>) -> String {
    let mut pairs: Vec<(&String, &String)> = hashes.iter().collect();
    pairs.sort();
    let mut hasher = blake3::Hasher::new();
    for (path, hash) in pairs {
        hasher.update(path.as_bytes());
        hasher.update(&[0]);
        hasher.update(hash.as_bytes());
        hasher.update(&[0]);
    }
    hasher.finalize().to_hex().to_string()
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
pub fn changed_files_since_hashes(
    previous: &HashMap<String, String>,
    current: &HashMap<String, String>,
) -> Vec<String> {
    let mut changed: Vec<String> = Vec::new();
    for (path, hash) in current {
        match previous.get(path) {
            Some(recorded) if recorded == hash => {}
            _ => changed.push(path.clone()),
        }
    }
    // Only paths absent from `current`, so this cannot repeat anything the loop
    // above pushed -- the result is duplicate-free by construction and needs no
    // `dedup`. Sorted purely so the changed-file list (and any fallback message
    // built from it) is deterministic.
    for path in previous.keys() {
        if !current.contains_key(path) {
            changed.push(path.clone());
        }
    }
    changed.sort();
    changed
}

/// Whether a changed path is PRESUMED INERT: structurally incapable of
/// affecting a test outcome, and therefore excluded from impact analysis
/// before the unknown-file check ever sees it.
///
/// ## Why this exists (measured, not hypothetical)
///
/// Coverage can only ever attribute files that EXECUTE, so a doc or CI file
/// is unknown to the graph forever -- and the unknown-file safety fallback
/// read that permanent unknown-ness as danger, every time. On a real repo
/// walk this was the single dominant cost: a boltons commit touching only
/// `CHANGELOG.md` ran all 468 tests ("no coverage data for CHANGELOG.md;
/// running all 468 known tests to stay safe") while the code-only commit
/// next to it selected 1. Every project's history is full of doc commits, so
/// the fallback fired constantly on exactly the files least able to break a
/// test.
///
/// ## The honesty budget being spent, stated plainly
///
/// This is a PRESUMPTION, not evidence. A suite genuinely CAN read its own
/// README (doctest-style codeblock checks exist); for such a file this list
/// under-selects, and no coverage mechanism can ever catch it (the file is
/// read, not imported -- pytest-testmon has exactly the same blind spot,
/// so this puts nitro at parity with the incumbent rather than behind it).
/// The list is therefore deliberately TIGHT: prose docs, license/changelog
/// files, git bookkeeping, and `.github/` CI config -- nothing that plausibly
/// feeds a test. Data-shaped files (`.json`, `.yaml`, `.txt`, `.toml`,
/// `.cfg`, `.ini`) are all ABSENT on purpose: fixtures and configs really do
/// change test outcomes, and they keep the full fallback treatment.
/// `NITRO_INERT=off` (read by the callers in `nitrod::run`, not here --
/// this stays a pure function) restores the old behavior for suites that
/// do test their own docs.
pub fn is_presumed_inert(path: &str) -> bool {
    let mut components = path.split('/');
    let first = components.next().unwrap_or("");
    if first == ".github" {
        return true;
    }
    let name = path.rsplit('/').next().unwrap_or(path);
    if matches!(
        name,
        ".gitignore" | ".gitattributes" | ".mailmap" | ".editorconfig"
    ) {
        return true;
    }
    let lower = name.to_ascii_lowercase();
    if let Some(extension) = lower.rsplit_once('.').map(|(_, ext)| ext) {
        if matches!(extension, "md" | "rst" | "markdown") {
            return true;
        }
    }
    const INERT_STEMS: &[&str] = &[
        "license",
        "licence",
        "changelog",
        "changes",
        "news",
        "authors",
        "contributors",
        "code_of_conduct",
        "notice",
        "copying",
    ];
    let stem = lower.split('.').next().unwrap_or(&lower);
    INERT_STEMS.contains(&stem)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The stat cache's two invariants, pinned at the unit level:
    /// (1) a matching (size, mtime) entry recorded strictly AFTER the file's
    /// mtime is served; (2) the racy-clean guard -- an entry whose recorded
    /// instant is not strictly after the file's mtime is NEVER served, so an
    /// edit landing in the same observable instant (or a coarse-mtime
    /// filesystem) always re-reads. An edit that changes size or mtime is a
    /// plain miss.
    #[test]
    fn scan_cache_serves_stat_matches_and_refuses_racy_entries() {
        use std::time::{Duration, SystemTime};
        let dir = std::env::temp_dir().join(format!(
            "nitro-scan-cache-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("a.py");
        std::fs::write(&file, "x = 1\n").unwrap();
        // Pin the mtime firmly in the past so recorded_at (now) is strictly
        // after it -- the trusted case, no sleeps needed.
        let old = SystemTime::now() - Duration::from_secs(10);
        filetime_set(&file, old);
        let meta = std::fs::symlink_metadata(&file).unwrap();

        let mut cache = ScanCache::default();
        cache.record(file.clone(), &meta, "hash-1".to_string());
        assert_eq!(cache.lookup(&file, &meta), Some("hash-1"));

        // Same size, same mtime, but the entry claims it was recorded AT the
        // file's exact mtime (not strictly after): racy, must refuse. Uses
        // the entry's own recorded mtime, not `old` -- utime truncates to
        // whole seconds, so the two differ by the fractional part.
        let recorded_mtime = cache.entries.get(&file).unwrap().mtime;
        cache.entries.get_mut(&file).unwrap().recorded_at = recorded_mtime;
        assert_eq!(cache.lookup(&file, &meta), None, "racy entry served");

        // Restore trust, then a real edit: same byte count, new mtime -- miss.
        cache.entries.get_mut(&file).unwrap().recorded_at = SystemTime::now();
        std::fs::write(&file, "x = 2\n").unwrap();
        let meta_after = std::fs::symlink_metadata(&file).unwrap();
        assert_eq!(cache.lookup(&file, &meta_after), None, "edit served stale");

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn filetime_set(path: &Path, when: std::time::SystemTime) {
        // std has no utime; shelling to touch keeps this dependency-free.
        let secs = when
            .duration_since(std::time::SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let out = std::process::Command::new("python3")
            .args([
                "-c",
                &format!("import os,sys; os.utime(sys.argv[1], ({secs}, {secs}))"),
                path.to_str().unwrap(),
            ])
            .output()
            .expect("python3 utime");
        assert!(out.status.success());
    }

    /// End to end: two cached scans of the same tree agree byte for byte
    /// with an uncached scan, and an edit between cached scans is seen.
    #[test]
    fn cached_scans_match_uncached_and_see_edits() {
        let dir = std::env::temp_dir().join(format!(
            "nitro-scan-cache-e2e-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for (name, body) in [("a.py", "def f():\n    return 1\n"), ("b.txt", "data\n")] {
            std::fs::write(dir.join(name), body).unwrap();
        }
        let git = |args: &[&str]| {
            assert!(std::process::Command::new("git")
                .args(args)
                .current_dir(&dir)
                .output()
                .unwrap()
                .status
                .success());
        };
        git(&["init", "-q"]);
        git(&["add", "."]);

        let mut cache = ScanCache::default();
        let first = scan_working_tree_cached(&dir, &mut cache).unwrap();
        let uncached = scan_working_tree(&dir).unwrap();
        assert_eq!(first.hashes, uncached.hashes);

        let second = scan_working_tree_cached(&dir, &mut cache).unwrap();
        assert_eq!(second.hashes, first.hashes, "cached rescan must agree");

        std::fs::write(dir.join("a.py"), "def f():\n    return 2\n").unwrap();
        let third = scan_working_tree_cached(&dir, &mut cache).unwrap();
        assert_ne!(
            third.hashes.get("a.py"),
            first.hashes.get("a.py"),
            "an edit between cached scans must be seen"
        );
        assert_eq!(third.hashes.get("b.txt"), first.hashes.get("b.txt"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Pins the digest to the published BLAKE3 test vectors.
    ///
    /// Recorded hashes are persisted state: every project's `.nitro/graph.json`
    /// holds hashes produced by whatever build wrote them. If a dependency bump or
    /// a feature change (the `pure` backend, say) ever altered the digest, every
    /// stored hash would stop matching and every project would silently take a
    /// full-suite fallback run on upgrade. This makes that a red test rather than a
    /// mystery slowdown, and doubles as proof that the pure-Rust and SIMD backends
    /// agree on output.
    #[test]
    fn hashes_match_the_published_blake3_test_vectors() {
        assert_eq!(
            hash_bytes(b""),
            "af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262"
        );
        assert_eq!(
            hash_bytes(b"abc"),
            "6437b3ac38465133ffb63b75273a8db548c558465d79db03fd359c6cd5bd9d85"
        );
    }

    /// The re-keying rules, isolated from git. The `../` form is what guarantees an
    /// out-of-project path can never collide with a real coverage key.
    #[test]
    fn paths_are_rekeyed_relative_to_the_project_directory() {
        assert_eq!(project_relative_key("app.py", ""), "app.py");
        assert_eq!(project_relative_key("backend/app.py", "backend/"), "app.py");
        assert_eq!(
            project_relative_key("shared/lib.py", "backend/"),
            "../shared/lib.py"
        );
        assert_eq!(
            project_relative_key("shared/lib.py", "a/b/"),
            "../../shared/lib.py"
        );
        // The trailing slash on the prefix is what stops a sibling whose name merely
        // starts with the project's name from being mistaken for part of it.
        assert_eq!(
            project_relative_key("backend2/app.py", "backend/"),
            "../backend2/app.py"
        );
    }

    #[test]
    fn inert_paths_are_docs_git_bookkeeping_and_ci_config_and_nothing_else() {
        for inert in [
            "README.md",
            "docs/api.rst",
            "CHANGELOG.md",
            "CHANGELOG",
            "LICENSE",
            "LICENSE.txt",
            "AUTHORS",
            ".gitignore",
            ".github/workflows/tests.yaml",
            "notes/design.markdown",
        ] {
            assert!(is_presumed_inert(inert), "{inert} should be inert");
        }
        // The other side is the load-bearing one: everything that can feed a
        // test -- source, fixtures, configs -- must keep full fallback
        // treatment. `.txt`/`.json`/`.yaml`/`.toml` are data until proven
        // otherwise.
        for live in [
            "app.py",
            "tests/fixtures/data.json",
            "tests/expected_output.txt",
            "config.yaml",
            "pyproject.toml",
            "setup.cfg",
            "tox.ini",
            "conftest.py",
            "src/readme_parser.py",
            "githubs/thing.py",
        ] {
            assert!(!is_presumed_inert(live), "{live} must NOT be inert");
        }
    }

    /// The benchmark-fleet finding, pinned: one testmon (or coverage.py) run
    /// in the same tree must not make every later nitro run fall back.
    #[test]
    fn test_tool_artifacts_are_never_scanned() {
        for artifact in [
            ".testmondata",
            // The sqlite WAL siblings the exact-name entry missed -- with
            // these in the tree a blind evaluation reproduced permanent
            // fallback plus mislabeled brand-new failures.
            ".testmondata-shm",
            ".testmondata-wal",
            "subdir/.testmondata-wal",
            ".coverage",
            ".coverage.myhost.12345.789",
            ".hypothesis/examples/deadbeef",
            ".mypy_cache/3.14/foo.meta.json",
            ".tox/py314/lib/thing.py",
        ] {
            assert!(is_never_scanned(artifact), "{artifact} must be excluded");
        }
        // Names that merely resemble artifacts stay scanned: a project source
        // file named coverage.py is real code.
        for real in ["coverage.py", "src/coverage.py", "tests/test_tox.py"] {
            assert!(!is_never_scanned(real), "{real} must stay scanned");
        }
    }
}
