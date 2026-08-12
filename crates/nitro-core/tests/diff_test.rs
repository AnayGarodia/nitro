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

fn tempfile_dir() -> std::path::PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);

    let counter = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!("nitro-diff-test-{}-{}", std::process::id(), counter));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}
