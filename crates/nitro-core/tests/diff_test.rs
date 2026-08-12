use std::fs;
use std::process::Command;

fn run(dir: &std::path::Path, args: &[&str]) {
    let status = Command::new("git").args(args).current_dir(dir).status().unwrap();
    assert!(status.success(), "git {:?} failed", args);
}

#[test]
fn changed_files_lists_files_modified_since_base_ref() {
    let dir = tempfile_dir();
    run(&dir, &["init", "-q"]);
    run(&dir, &["config", "user.email", "test@test.com"]);
    run(&dir, &["config", "user.name", "test"]);

    fs::write(dir.join("a.py"), "x = 1\n").unwrap();
    fs::write(dir.join("b.py"), "y = 2\n").unwrap();
    run(&dir, &["add", "."]);
    run(&dir, &["commit", "-q", "-m", "initial"]);
    run(&dir, &["tag", "base"]);

    fs::write(dir.join("a.py"), "x = 2\n").unwrap();
    run(&dir, &["add", "."]);
    run(&dir, &["commit", "-q", "-m", "change a"]);

    let files = nitro_core::diff::changed_files(&dir, Some("base")).unwrap();
    assert_eq!(files, vec!["a.py".to_string()]);
}

#[test]
fn no_base_ref_diffs_against_working_tree_head() {
    let dir = tempfile_dir();
    run(&dir, &["init", "-q"]);
    run(&dir, &["config", "user.email", "test@test.com"]);
    run(&dir, &["config", "user.name", "test"]);
    fs::write(dir.join("a.py"), "x = 1\n").unwrap();
    run(&dir, &["add", "."]);
    run(&dir, &["commit", "-q", "-m", "initial"]);

    fs::write(dir.join("a.py"), "x = 2\n").unwrap();

    let files = nitro_core::diff::changed_files(&dir, None).unwrap();
    assert_eq!(files, vec!["a.py".to_string()]);
}

#[test]
fn base_ref_starting_with_dash_is_rejected() {
    let dir = tempfile_dir();
    run(&dir, &["init", "-q"]);
    run(&dir, &["config", "user.email", "test@test.com"]);
    run(&dir, &["config", "user.name", "test"]);
    fs::write(dir.join("a.py"), "x = 1\n").unwrap();
    run(&dir, &["add", "."]);
    run(&dir, &["commit", "-q", "-m", "initial"]);

    // Attempt to inject git flags via base_ref starting with dash
    let result = nitro_core::diff::changed_files(&dir, Some("--output=/tmp/pwned"));
    assert!(result.is_err(), "should reject base_ref starting with dash");

    // Also test other flag patterns
    let result = nitro_core::diff::changed_files(&dir, Some("-output"));
    assert!(result.is_err(), "should reject base_ref starting with single dash");
}

// --- hash-based "changed since nitro's own last run" ---

fn init_repo_with_one_committed_file() -> std::path::PathBuf {
    let dir = tempfile_dir();
    run(&dir, &["init", "-q"]);
    run(&dir, &["config", "user.email", "test@test.com"]);
    run(&dir, &["config", "user.name", "test"]);
    fs::write(dir.join("a.py"), "x = 1\n").unwrap();
    run(&dir, &["add", "."]);
    run(&dir, &["commit", "-q", "-m", "initial"]);
    dir
}

/// The core property: an unchanged tree produces an empty changed-files list, no
/// matter how long ago the last commit was. This is what the git-index diff cannot
/// do across a no-commit agent session.
#[test]
fn a_tree_that_has_not_changed_since_the_last_scan_reports_nothing_changed() {
    let dir = init_repo_with_one_committed_file();
    let first = nitro_core::diff::hash_working_tree(&dir).unwrap();
    let second = nitro_core::diff::hash_working_tree(&dir).unwrap();

    assert!(nitro_core::diff::changed_files_since_hashes(&first, &second).is_empty());
}

#[test]
fn a_modified_tracked_file_is_reported_as_changed_against_the_recorded_hashes() {
    let dir = init_repo_with_one_committed_file();
    let before = nitro_core::diff::hash_working_tree(&dir).unwrap();

    fs::write(dir.join("a.py"), "x = 2\n").unwrap();
    let after = nitro_core::diff::hash_working_tree(&dir).unwrap();

    assert_eq!(nitro_core::diff::changed_files_since_hashes(&before, &after), vec!["a.py".to_string()]);
}

/// A file with no recorded prior hash counts as changed. This is the safety
/// constraint stated in the brief: absence of a baseline is itself "unknown", and
/// the changed-files list must surface it so `impacted_tests` gets the chance to
/// trip its unknown-file fallback.
#[test]
fn a_file_with_no_recorded_hash_at_all_counts_as_changed() {
    let dir = init_repo_with_one_committed_file();
    let current = nitro_core::diff::hash_working_tree(&dir).unwrap();

    let changed = nitro_core::diff::changed_files_since_hashes(&std::collections::HashMap::new(), &current);
    assert!(changed.contains(&"a.py".to_string()), "an empty baseline must report every file as changed: {changed:?}");
}

/// The pre-existing gap in `changed_files(dir, None)`, closed. A brand-new file
/// that has never been `git add`ed is invisible to `git diff --name-only` -- this
/// test asserts that directly, so the gap is pinned rather than described -- while
/// the hash scan sees it. An agent writing a new test file and immediately running
/// nitro is an entirely ordinary thing to happen.
#[test]
fn a_brand_new_untracked_file_is_invisible_to_git_diff_but_seen_by_the_hash_scan() {
    let dir = init_repo_with_one_committed_file();
    let before = nitro_core::diff::hash_working_tree(&dir).unwrap();

    fs::write(dir.join("test_brand_new.py"), "def test_new():\n    assert True\n").unwrap();

    let git_diff = nitro_core::diff::changed_files(&dir, None).unwrap();
    assert!(
        !git_diff.contains(&"test_brand_new.py".to_string()),
        "documents the old mechanism's gap: plain `git diff --name-only` does not report untracked files, got {git_diff:?}"
    );

    let after = nitro_core::diff::hash_working_tree(&dir).unwrap();
    let changed = nitro_core::diff::changed_files_since_hashes(&before, &after);
    assert!(changed.contains(&"test_brand_new.py".to_string()), "the hash scan must see the new file: {changed:?}");
}

#[test]
fn a_deleted_file_is_reported_as_changed_against_the_recorded_hashes() {
    let dir = init_repo_with_one_committed_file();
    let before = nitro_core::diff::hash_working_tree(&dir).unwrap();

    fs::remove_file(dir.join("a.py")).unwrap();
    let after = nitro_core::diff::hash_working_tree(&dir).unwrap();

    assert_eq!(nitro_core::diff::changed_files_since_hashes(&before, &after), vec!["a.py".to_string()]);
}

/// Nitro's own state directory must never be scanned. `.nitro/graph.json` is
/// rewritten after every run, so if a project doesn't gitignore `.nitro`, including
/// it would make nitro's own bookkeeping look like a changed file with no coverage
/// on every single invocation -- tripping the safety fallback and running the whole
/// suite every time, which is worse than the growth bug being fixed here.
#[test]
fn nitros_own_state_directory_is_never_scanned() {
    let dir = init_repo_with_one_committed_file();
    fs::create_dir_all(dir.join(".nitro")).unwrap();
    fs::write(dir.join(".nitro").join("graph.json"), "{}").unwrap();

    let first = nitro_core::diff::hash_working_tree(&dir).unwrap();
    assert!(!first.keys().any(|k| k.starts_with(".nitro/")), "`.nitro` must be excluded from the scan: {first:?}");

    // Rewriting it, exactly as the daemon does after every run, must not register
    // as a change.
    fs::write(dir.join(".nitro").join("graph.json"), r#"{"all_tests":["test_a"]}"#).unwrap();
    let second = nitro_core::diff::hash_working_tree(&dir).unwrap();
    assert!(nitro_core::diff::changed_files_since_hashes(&first, &second).is_empty());
}

#[test]
fn gitignored_files_are_not_scanned() {
    let dir = init_repo_with_one_committed_file();
    fs::write(dir.join(".gitignore"), "ignored.py\n").unwrap();
    fs::write(dir.join("ignored.py"), "junk = 1\n").unwrap();

    let hashes = nitro_core::diff::hash_working_tree(&dir).unwrap();
    assert!(!hashes.contains_key("ignored.py"), "gitignored files must stay out of the scan: {hashes:?}");
}

/// The hash scan must fail the same way the git diff does outside a repository, so
/// the daemon's "failed to compute changed files" error path is unchanged.
#[test]
fn hashing_a_directory_that_is_not_a_git_repository_is_an_error() {
    let dir = tempfile_dir();
    assert!(nitro_core::diff::hash_working_tree(&dir).is_err());
}

fn tempfile_dir() -> std::path::PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);

    let counter = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!("nitro-diff-test-{}-{}", std::process::id(), counter));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}
