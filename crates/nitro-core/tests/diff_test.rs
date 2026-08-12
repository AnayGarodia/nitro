use std::fs;
use std::process::Command;

fn run(dir: &std::path::Path, args: &[&str]) {
    let status = Command::new("git")
        .args(args)
        .current_dir(dir)
        .status()
        .unwrap();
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
    assert!(
        result.is_err(),
        "should reject base_ref starting with single dash"
    );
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
    let first = nitro_core::diff::scan_working_tree(&dir).unwrap().hashes;
    let second = nitro_core::diff::scan_working_tree(&dir).unwrap().hashes;

    assert!(nitro_core::diff::changed_files_since_hashes(&first, &second).is_empty());
}

#[test]
fn a_modified_tracked_file_is_reported_as_changed_against_the_recorded_hashes() {
    let dir = init_repo_with_one_committed_file();
    let before = nitro_core::diff::scan_working_tree(&dir).unwrap().hashes;

    fs::write(dir.join("a.py"), "x = 2\n").unwrap();
    let after = nitro_core::diff::scan_working_tree(&dir).unwrap().hashes;

    assert_eq!(
        nitro_core::diff::changed_files_since_hashes(&before, &after),
        vec!["a.py".to_string()]
    );
}

/// A file with no recorded prior hash counts as changed. This is the safety
/// constraint stated in the brief: absence of a baseline is itself "unknown", and
/// the changed-files list must surface it so `impacted_tests` gets the chance to
/// trip its unknown-file fallback.
#[test]
fn a_file_with_no_recorded_hash_at_all_counts_as_changed() {
    let dir = init_repo_with_one_committed_file();
    let current = nitro_core::diff::scan_working_tree(&dir).unwrap().hashes;

    let changed =
        nitro_core::diff::changed_files_since_hashes(&std::collections::HashMap::new(), &current);
    assert!(
        changed.contains(&"a.py".to_string()),
        "an empty baseline must report every file as changed: {changed:?}"
    );
}

/// The pre-existing gap in `changed_files(dir, None)`, closed. A brand-new file
/// that has never been `git add`ed is invisible to `git diff --name-only` -- this
/// test asserts that directly, so the gap is pinned rather than described -- while
/// the hash scan sees it. An agent writing a new test file and immediately running
/// nitro is an entirely ordinary thing to happen.
#[test]
fn a_brand_new_untracked_file_is_invisible_to_git_diff_but_seen_by_the_hash_scan() {
    let dir = init_repo_with_one_committed_file();
    let before = nitro_core::diff::scan_working_tree(&dir).unwrap().hashes;

    fs::write(
        dir.join("test_brand_new.py"),
        "def test_new():\n    assert True\n",
    )
    .unwrap();

    let git_diff = nitro_core::diff::changed_files(&dir, None).unwrap();
    assert!(
        !git_diff.contains(&"test_brand_new.py".to_string()),
        "documents the old mechanism's gap: plain `git diff --name-only` does not report untracked files, got {git_diff:?}"
    );

    let after = nitro_core::diff::scan_working_tree(&dir).unwrap().hashes;
    let changed = nitro_core::diff::changed_files_since_hashes(&before, &after);
    assert!(
        changed.contains(&"test_brand_new.py".to_string()),
        "the hash scan must see the new file: {changed:?}"
    );
}

#[test]
fn a_deleted_file_is_reported_as_changed_against_the_recorded_hashes() {
    let dir = init_repo_with_one_committed_file();
    let before = nitro_core::diff::scan_working_tree(&dir).unwrap().hashes;

    fs::remove_file(dir.join("a.py")).unwrap();
    let after = nitro_core::diff::scan_working_tree(&dir).unwrap().hashes;

    assert_eq!(
        nitro_core::diff::changed_files_since_hashes(&before, &after),
        vec!["a.py".to_string()]
    );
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

    let first = nitro_core::diff::scan_working_tree(&dir).unwrap().hashes;
    assert!(
        !first.keys().any(|k| k.starts_with(".nitro/")),
        "`.nitro` must be excluded from the scan: {first:?}"
    );

    // Rewriting it, exactly as the daemon does after every run, must not register
    // as a change.
    fs::write(
        dir.join(".nitro").join("graph.json"),
        r#"{"all_tests":["test_a"]}"#,
    )
    .unwrap();
    let second = nitro_core::diff::scan_working_tree(&dir).unwrap().hashes;
    assert!(nitro_core::diff::changed_files_since_hashes(&first, &second).is_empty());
}

#[test]
fn gitignored_files_are_not_scanned() {
    let dir = init_repo_with_one_committed_file();
    fs::write(dir.join(".gitignore"), "ignored.py\n").unwrap();
    fs::write(dir.join("ignored.py"), "junk = 1\n").unwrap();

    let hashes = nitro_core::diff::scan_working_tree(&dir).unwrap().hashes;
    assert!(
        !hashes.contains_key("ignored.py"),
        "gitignored files must stay out of the scan: {hashes:?}"
    );
}

/// The hash scan must fail the same way the git diff does outside a repository, so
/// the daemon's "failed to compute changed files" error path is unchanged.
#[test]
fn hashing_a_directory_that_is_not_a_git_repository_is_an_error() {
    let dir = tempfile_dir();
    assert!(nitro_core::diff::scan_working_tree(&dir).is_err());
}

// --- Detection parity with repository-wide `git diff`: submodules, and a project
// directory nested inside a larger repository. Both are shapes where scanning only
// the project directory sees LESS than `git diff --name-only` did, which would turn
// what used to be a safe fallback into a silent skip. ---

/// Creates `<dir>/<name>` as a git repository containing `lib.py`, then registers it
/// in the outer repository as a gitlink. A plain `git add` of a nested repository
/// records mode 160000 (verified), which is the same on-disk shape as a submodule
/// without needing `git submodule add`'s file-transport permissions.
fn add_nested_repo_as_gitlink(dir: &std::path::Path, name: &str) {
    let nested = dir.join(name);
    fs::create_dir_all(&nested).unwrap();
    run(&nested, &["init", "-q"]);
    run(&nested, &["config", "user.email", "test@test.com"]);
    run(&nested, &["config", "user.name", "test"]);
    fs::write(nested.join("lib.py"), "def lib():\n    return 1\n").unwrap();
    run(&nested, &["add", "."]);
    run(&nested, &["commit", "-q", "-m", "nested initial"]);
    run(dir, &["add", name]);
    run(dir, &["commit", "-q", "-m", "add gitlink"]);
}

/// `git ls-files` reports a submodule as ONE gitlink path and never lists what is
/// inside it, and that path is a directory on disk -- so a scan that skips
/// non-regular files hashes no submodule source at all. Coverage still records
/// `vendor/lib.py` into `known_files`, so an edit there would produce zero changed
/// files and silently skip the tests covering it. `git diff --name-only` reported
/// `vendor` (asserted here, so the parity being restored is pinned rather than
/// described), which tripped the unknown-file fallback.
#[test]
fn an_edit_inside_a_submodule_is_detected_and_keyed_by_its_path_in_the_outer_repo() {
    let dir = init_repo_with_one_committed_file();
    add_nested_repo_as_gitlink(&dir, "vendor");

    let before = nitro_core::diff::scan_working_tree(&dir).unwrap().hashes;
    assert!(
        before.contains_key("vendor/lib.py"),
        "submodule contents must be hashed under the path the outer repo (and coverage) sees them at: {before:?}"
    );

    fs::write(
        dir.join("vendor").join("lib.py"),
        "def lib():\n    return 2\n",
    )
    .unwrap();

    let git_diff = nitro_core::diff::changed_files(&dir, None).unwrap();
    assert!(
        git_diff.contains(&"vendor".to_string()),
        "the old mechanism reported the gitlink itself, which is the detection this scan has to match: {git_diff:?}"
    );

    let after = nitro_core::diff::scan_working_tree(&dir).unwrap().hashes;
    assert_eq!(
        nitro_core::diff::changed_files_since_hashes(&before, &after),
        vec!["vendor/lib.py".to_string()]
    );
}

/// The reason submodule state is hashed per file rather than by the cheaper
/// `rev-parse HEAD` + `status --porcelain` route. Porcelain output names files and
/// status codes, not contents: this second edit to the same file renders as the
/// identical ` M lib.py` the first edit did, so a hash built from it would be
/// unchanged and the edit silently skipped. This test is what stops that
/// "simplification" from being made later.
#[test]
fn a_second_edit_to_the_same_submodule_file_is_also_detected() {
    let dir = init_repo_with_one_committed_file();
    add_nested_repo_as_gitlink(&dir, "vendor");

    fs::write(
        dir.join("vendor").join("lib.py"),
        "def lib():\n    return 2\n",
    )
    .unwrap();
    let after_first_edit = nitro_core::diff::scan_working_tree(&dir).unwrap().hashes;

    fs::write(
        dir.join("vendor").join("lib.py"),
        "def lib():\n    return 3\n",
    )
    .unwrap();
    let after_second_edit = nitro_core::diff::scan_working_tree(&dir).unwrap().hashes;

    assert_eq!(
        nitro_core::diff::changed_files_since_hashes(&after_first_edit, &after_second_edit),
        vec!["vendor/lib.py".to_string()],
        "the file is dirty in both scans, so anything keyed on git's status output would see no change here"
    );
}

/// An uninitialized submodule is an empty directory with no `.git`, and `git
/// ls-files` run inside one does NOT fail -- git walks up to the outer repository
/// and exits 0. So the gitlink still has to get an entry, or initializing it later
/// would be the only signal and deinitializing it none at all.
#[test]
fn an_uninitialized_submodule_directory_still_gets_an_entry() {
    let dir = init_repo_with_one_committed_file();
    add_nested_repo_as_gitlink(&dir, "vendor");
    fs::remove_dir_all(dir.join("vendor")).unwrap();
    fs::create_dir_all(dir.join("vendor")).unwrap(); // present but never checked out

    let before = nitro_core::diff::scan_working_tree(&dir).unwrap().hashes;
    assert!(
        before.contains_key("vendor"),
        "an unscannable gitlink must still be tracked: {before:?}"
    );
    assert!(!before.contains_key("vendor/lib.py"));
}

/// Sets up a monorepo: `backend/` (the nitro project) and `shared/` (a sibling the
/// project's tests may well import).
fn init_monorepo_with_a_project_subdirectory() -> std::path::PathBuf {
    let dir = tempfile_dir();
    run(&dir, &["init", "-q"]);
    run(&dir, &["config", "user.email", "test@test.com"]);
    run(&dir, &["config", "user.name", "test"]);
    fs::create_dir_all(dir.join("backend")).unwrap();
    fs::create_dir_all(dir.join("shared")).unwrap();
    fs::write(dir.join("backend").join("app.py"), "x = 1\n").unwrap();
    fs::write(dir.join("shared").join("lib.py"), "y = 1\n").unwrap();
    run(&dir, &["add", "."]);
    run(&dir, &["commit", "-q", "-m", "initial"]);
    dir
}

/// When the project directory is a subdirectory of a larger repository, `git diff
/// --name-only` was repository-wide, so an edit anywhere tripped the unknown-file
/// fallback. A scan anchored at the project directory would see only `backend/`,
/// making an edit to `shared/lib.py` produce zero changed files -- a silent skip
/// where there used to be a fallback.
///
/// Keys are asserted in both directions, because both halves matter: in-project
/// files must stay project-relative so they line up with coverage's keys and can be
/// selected against normally, and out-of-project files must NOT, so they always read
/// as unknown.
#[test]
fn an_edit_outside_the_project_directory_but_inside_the_repo_is_still_detected() {
    let root = init_monorepo_with_a_project_subdirectory();
    let project = root.join("backend");

    let before = nitro_core::diff::scan_working_tree(&project)
        .unwrap()
        .hashes;
    assert!(
        before.contains_key("app.py"),
        "in-project files must be keyed relative to the project dir: {before:?}"
    );
    assert!(
        before.contains_key("../shared/lib.py"),
        "the rest of the repo must still be in view: {before:?}"
    );

    fs::write(root.join("shared").join("lib.py"), "y = 2\n").unwrap();

    let git_diff = nitro_core::diff::changed_files(&project, None).unwrap();
    assert!(
        git_diff.contains(&"shared/lib.py".to_string()),
        "the old mechanism saw repo-wide changes from a subdirectory, which is the detection to match: {git_diff:?}"
    );

    let after = nitro_core::diff::scan_working_tree(&project)
        .unwrap()
        .hashes;
    assert_eq!(
        nitro_core::diff::changed_files_since_hashes(&before, &after),
        vec!["../shared/lib.py".to_string()]
    );
}

/// The trailing slash on the computed prefix is load-bearing: without it,
/// `backend2/` would `starts_with("backend")` and its files would be keyed as though
/// they were inside `backend/`, colliding with real project paths.
#[test]
fn a_sibling_directory_with_a_shared_name_prefix_is_not_treated_as_inside_the_project() {
    let root = init_monorepo_with_a_project_subdirectory();
    fs::create_dir_all(root.join("backend2")).unwrap();
    fs::write(root.join("backend2").join("app.py"), "z = 1\n").unwrap();
    run(&root, &["add", "."]);
    run(&root, &["commit", "-q", "-m", "sibling"]);

    let hashes = nitro_core::diff::scan_working_tree(&root.join("backend"))
        .unwrap()
        .hashes;
    assert!(
        hashes.contains_key("../backend2/app.py"),
        "a sibling must be keyed as outside the project: {hashes:?}"
    );
    assert!(
        hashes.contains_key("app.py"),
        "the project's own file must still be keyed project-relative: {hashes:?}"
    );
    assert!(
        !hashes.contains_key("2/app.py"),
        "a naive prefix strip would produce this: {hashes:?}"
    );
}

/// A sibling project's `.nitro` must be excluded too. Its own daemon rewrites
/// `graph.json` after every run, and now that the scan is repository-wide, letting
/// that through would make THIS project fall back on every single invocation.
#[test]
fn a_sibling_projects_nitro_directory_is_excluded_from_a_repo_wide_scan() {
    let root = init_monorepo_with_a_project_subdirectory();
    fs::create_dir_all(root.join("frontend").join(".nitro")).unwrap();
    fs::write(
        root.join("frontend").join(".nitro").join("graph.json"),
        "{}",
    )
    .unwrap();

    let before = nitro_core::diff::scan_working_tree(&root.join("backend"))
        .unwrap()
        .hashes;
    fs::write(
        root.join("frontend").join(".nitro").join("graph.json"),
        r#"{"all_tests":["t"]}"#,
    )
    .unwrap();
    let after = nitro_core::diff::scan_working_tree(&root.join("backend"))
        .unwrap()
        .hashes;

    assert!(nitro_core::diff::changed_files_since_hashes(&before, &after).is_empty());
}

fn tempfile_dir() -> std::path::PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);

    let counter = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!(
        "nitro-diff-test-{}-{}",
        std::process::id(),
        counter
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}
