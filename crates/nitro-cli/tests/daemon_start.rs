// Integration tests for `nitro run`'s daemon-startup diagnosability fix
// (`src/daemon.rs`): a real, failing `nitrod` used to leave the user with
// nothing but "nitrod did not become ready in time" -- its actual stderr was
// discarded (`Stdio::null()`). These exec the real, built `nitro` binary
// (via `CARGO_BIN_EXE_nitro`) as a subprocess, exactly the way a user
// invokes it, and check what actually reaches the terminal.
//
// Three scenarios, matching this fix's three concerns:
//   1. A project path long enough that `<project>/.nitro/nitrod.sock`
//      exceeds the platform's `sun_path` limit -- must be caught by a
//      preflight check BEFORE `nitrod` is even spawned, not discovered only
//      after waiting out the full startup timeout.
//   2. A normal, successful startup -- output must stay exactly as terse as
//      before this fix; nothing new may leak onto stdout/stderr on success.
//   3. A `nitrod` that fails to start for some OTHER reason (simulated here
//      by a fake `nitrod` on `PATH`) -- proves the general stderr-surfacing
//      mechanism, not just the one specially-cased SUN_LEN path.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::Instant;

fn nitro_bin() -> &'static str {
    env!("CARGO_BIN_EXE_nitro")
}

/// `nitrod` is a *separate* crate from `nitro-cli`, so Cargo does not set a
/// `CARGO_BIN_EXE_nitrod` for this test the way it does for `nitro-cli`'s
/// own `CARGO_BIN_EXE_nitro` -- that variable only ever covers a package's
/// own binary targets. `cargo test --workspace` also does not, by itself,
/// produce the plain-named `target/<profile>/nitrod` artifact these tests
/// need on `PATH` (only test-harness copies under `target/<profile>/deps/`
/// with hashed names, which are not resolvable as a plain `nitrod` command).
/// So this builds it explicitly, in the same profile `nitro`'s own
/// `CARGO_BIN_EXE_nitro` was built in -- by the time this runs, `nitrod`'s
/// own dependency graph is already compiled (this workspace's own
/// `cargo test --workspace` run got there first), so this is just the final
/// link/copy step and is fast even the first time.
fn ensure_nitrod_built() -> PathBuf {
    let nitro_path = PathBuf::from(nitro_bin());
    let bin_dir = nitro_path
        .parent()
        .expect("CARGO_BIN_EXE_nitro should have a parent directory");
    let nitrod_path = bin_dir.join("nitrod");
    if nitrod_path.exists() {
        return nitrod_path;
    }

    let release = bin_dir
        .file_name()
        .map(|name| name == "release")
        .unwrap_or(false);
    let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("crates/nitro-cli should be two levels under the workspace root");

    let mut cmd = Command::new(env!("CARGO"));
    cmd.args(["build", "-p", "nitrod", "--bin", "nitrod"])
        .current_dir(workspace_root);
    if release {
        cmd.arg("--release");
    }
    let status = cmd.status().expect("cargo build -p nitrod should run");
    assert!(status.success(), "building nitrod's binary failed");
    assert!(
        nitrod_path.exists(),
        "nitrod binary should exist at {} after building it",
        nitrod_path.display()
    );
    nitrod_path
}

/// `PATH` with `nitrod`'s directory prepended, plus whatever the ambient
/// environment already has (needed for `git`, `python3`, etc.) -- mirrors
/// what a real installed environment looks like (both binaries resolved via
/// `PATH`, per `daemon.rs`'s own doc comment on `Command::new("nitrod")`).
fn path_with_nitrod() -> std::ffi::OsString {
    let nitrod_dir = ensure_nitrod_built()
        .parent()
        .expect("nitrod path should have a parent directory")
        .to_path_buf();
    let existing = std::env::var_os("PATH").unwrap_or_default();
    let mut paths = vec![nitrod_dir];
    paths.extend(std::env::split_paths(&existing));
    std::env::join_paths(paths).expect("PATH should join")
}

fn git(dir: &Path, args: &[&str]) {
    let status = Command::new("git")
        .args(args)
        .current_dir(dir)
        .status()
        .expect("git should run");
    assert!(status.success(), "git {args:?} failed in {}", dir.display());
}

fn write_passing_fixture(dir: &Path) {
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(dir.join("foo.py"), "def add(a, b):\n    return a + b\n").unwrap();
    std::fs::write(
        dir.join("test_foo.py"),
        "from foo import add\n\ndef test_add():\n    assert add(1, 2) == 3\n",
    )
    .unwrap();
    git(dir, &["init", "-q"]);
    git(dir, &["config", "user.email", "t@t.com"]);
    git(dir, &["config", "user.name", "t"]);
    git(dir, &["add", "."]);
    git(dir, &["commit", "-q", "-m", "init"]);
}

/// A short base directory for fixtures that must NOT trip the SUN_LEN
/// preflight check themselves. `std::env::temp_dir()` is the wrong choice
/// for these: on macOS it resolves (via `getcwd()` after `chdir`, which
/// `nitrod` relies on to compute its own absolute socket path) to something
/// like `/private/var/folders/<hash>/<hash>/T/`, which is already 50+ bytes
/// on its own -- verified empirically while writing these tests, a fixture
/// directory name of entirely ordinary length under that base was enough to
/// push `<dir>/.nitro/nitrod.sock` over the 103-byte limit, making the
/// happy-path and general-failure tests below fail for the SUN_LEN reason
/// instead of the reason they actually test. `/tmp` resolves to
/// `/private/tmp` on macOS (via the same symlink-then-`getcwd()` path) --
/// only 12 bytes, leaving comfortable headroom.
fn short_temp_base() -> PathBuf {
    PathBuf::from("/tmp")
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).to_string()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).to_string()
}

/// Best-effort cleanup for a daemon spawned during a test: `nitrod` is a
/// genuine background process, deliberately left running after `nitro run`
/// exits (that is the whole point of a warm daemon), so a test that starts a
/// real one must tear it down itself or leak a process (and a listening
/// socket) past the end of the test run.
///
/// Deliberately does NOT use `lsof <socket-path>` (path-based matching): that
/// mode failed to find a process this test itself could see running and
/// holding the socket open, verified by hand while writing this helper --
/// apparently unreliable across the `/tmp` -> `/private/tmp` symlink macOS
/// resolves cwd-relative paths through. `lsof -p <pid>`, by contrast, works
/// reliably and lists the process's open files by name, so this instead
/// lists every `nitrod` process on the machine (`pgrep -x`, since other
/// worktrees/sessions on the same machine may have their own unrelated
/// daemons running -- this must not touch those) and kills only the one(s)
/// whose open files include this fixture's own, canonicalized socket path.
fn kill_daemon_for(dir: &Path) {
    let resolved_dir = match std::fs::canonicalize(dir) {
        Ok(p) => p,
        Err(_) => return,
    };
    let sock = resolved_dir
        .join(".nitro")
        .join("nitrod.sock")
        .to_string_lossy()
        .to_string();

    let pgrep = match Command::new("pgrep").args(["-x", "nitrod"]).output() {
        Ok(output) => output,
        Err(_) => return,
    };
    for pid in String::from_utf8_lossy(&pgrep.stdout).split_whitespace() {
        let owns_our_socket = Command::new("lsof")
            .args(["-p", pid])
            .output()
            .map(|out| String::from_utf8_lossy(&out.stdout).contains(&sock))
            .unwrap_or(false);
        if owns_our_socket {
            let _ = Command::new("kill").args(["-9", pid]).status();
        }
    }
}

// --- 1. The SUN_LEN scenario ---

/// THE REAL BUG this whole fix exists for: a project path long enough that
/// `<project>/.nitro/nitrod.sock` cannot fit in a `sockaddr_un` on this
/// platform. Before this fix, `nitrod` exited immediately with
/// `Error: path must be shorter than SUN_LEN`, but the CLI had nulled its
/// stderr, so the user only ever saw the generic timeout message after
/// waiting out the full ~5s startup window.
///
/// Regression-tests both halves of the fix for this specific case: the
/// preflight check fires (a specific, actionable message, not the generic
/// timeout) AND it fires fast (before spawning `nitrod` and waiting out the
/// timeout at all) -- a implementation that only surfaced the OS's own
/// SUN_LEN error via the general stderr-capture mechanism, without the
/// preflight, would still pass a message-content-only check but fail the
/// timing assertion below.
#[test]
fn a_socket_path_too_long_for_sun_path_gets_a_fast_specific_preflight_error() {
    let long_component = "x".repeat(150);
    let dir = std::env::temp_dir()
        .join(format!("nitro-cli-sunlen-test-{}", std::process::id()))
        .join(&long_component)
        .join(&long_component);
    let _ = std::fs::remove_dir_all(
        std::env::temp_dir().join(format!("nitro-cli-sunlen-test-{}", std::process::id())),
    );
    write_passing_fixture(&dir);

    let full_sock_len = dir
        .join(".nitro")
        .join("nitrod.sock")
        .to_string_lossy()
        .len();
    assert!(
        full_sock_len > nitro_core::socket::MAX_SOCKET_PATH_BYTES,
        "test setup sanity: the fixture path must actually exceed the platform's \
         sun_path limit ({} bytes) for this test to mean anything, got {full_sock_len} bytes",
        nitro_core::socket::MAX_SOCKET_PATH_BYTES
    );

    let start = Instant::now();
    let output = Command::new(nitro_bin())
        .arg("run")
        .current_dir(&dir)
        .env("PATH", path_with_nitrod())
        .output()
        .expect("nitro run should execute");
    let elapsed = start.elapsed();

    assert!(
        !output.status.success(),
        "a socket path that cannot fit in sun_path must fail: {}",
        stdout(&output)
    );
    let err = stderr(&output);
    assert!(
        err.contains("too long for a Unix socket"),
        "expected a specific too-long-for-a-socket message, got: {err}"
    );
    assert!(
        err.to_lowercase().contains("shorter path"),
        "expected the error to suggest the actionable fix, got: {err}"
    );
    assert!(
        !err.contains("did not become ready in time"),
        "the preflight check must produce ITS OWN specific message, not fall through to the \
         generic timeout message: {err}"
    );
    assert!(
        elapsed.as_secs() < 4,
        "the preflight check must fail BEFORE spawning nitrod and waiting out the ~5s startup \
         window, not after -- took {elapsed:?}: {err}"
    );

    let _ = std::fs::remove_dir_all(
        std::env::temp_dir().join(format!("nitro-cli-sunlen-test-{}", std::process::id())),
    );
}

// --- 2. The happy path stays clean ---

/// A normal, successful `nitro run` that has to start a fresh daemon (first
/// invocation against this fixture -- no warm daemon yet). The whole point
/// of writing `nitrod`'s stderr to a file instead of just inheriting it is
/// that a clean startup must produce EXACTLY the same terse output it always
/// has -- this is the other half of the fix's own stated constraint.
#[test]
fn a_normal_successful_daemon_startup_produces_unchanged_terse_output() {
    let dir = short_temp_base().join(format!(
        "nitro-cli-daemon-happy-path-test-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    write_passing_fixture(&dir);

    let output = Command::new(nitro_bin())
        .args(["run", "--base-ref", "HEAD"])
        .current_dir(&dir)
        .env("PATH", path_with_nitrod())
        .env(
            "PYTHONPATH",
            concat!(env!("CARGO_MANIFEST_DIR"), "/../../python"),
        )
        .output()
        .expect("nitro run should execute");

    let out = stdout(&output);
    let err = stderr(&output);

    assert!(
        output.status.success(),
        "a normal successful run must exit 0 -- stdout: {out}, stderr: {err}"
    );
    assert!(
        err.is_empty(),
        "a clean successful daemon startup must add NO stderr output -- this is the exact \
         noise-on-success this fix must not introduce, got: {err}"
    );
    assert!(
        out.contains("selected") && out.contains("passed"),
        "expected the normal terse run summary line, got: {out}"
    );
    assert!(
        !out.contains("nitrod-startup.log") && !out.contains("nitrod:"),
        "the daemon's startup log must never be echoed into stdout on a successful run: {out}"
    );

    // The startup log is still written (it's the mechanism a failure would
    // read from) -- it just must never be surfaced when nothing went wrong.
    assert!(
        dir.join(".nitro").join("nitrod-startup.log").exists(),
        "the startup log should exist even on success, simply unread"
    );

    kill_daemon_for(&dir);
    let _ = std::fs::remove_dir_all(&dir);
}

// --- 3. General stderr surfacing, beyond the one special-cased SUN_LEN check ---

/// A `nitrod` that fails to start for some reason OTHER than SUN_LEN --
/// simulated with a fake executable named `nitrod` placed first on `PATH`,
/// standing in for any of the real failure modes named in the task
/// (`python3` missing, `nitro_worker` not importable, a port/permission
/// problem): something that makes the real `nitrod` binary exit immediately
/// with a message on stderr. Proves the general capture-and-surface
/// mechanism (`daemon.rs`'s startup-log file + `child.try_wait()` check)
/// works for an arbitrary failure, not only the one path with its own
/// dedicated preflight check.
#[test]
fn a_daemon_that_exits_immediately_for_any_reason_surfaces_its_real_stderr() {
    let dir = short_temp_base().join(format!(
        "nitro-cli-daemon-fake-failure-test-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    write_passing_fixture(&dir);

    let fake_bin_dir =
        std::env::temp_dir().join(format!("nitro-cli-fake-nitrod-bin-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&fake_bin_dir);
    std::fs::create_dir_all(&fake_bin_dir).unwrap();
    let fake_nitrod = fake_bin_dir.join("nitrod");
    std::fs::write(
        &fake_nitrod,
        "#!/bin/sh\necho \"nitrod: simulated startup failure: no module named 'nitro_worker'\" 1>&2\nexit 3\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(&fake_nitrod).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&fake_nitrod, perms).unwrap();
    }

    // The fake bin directory goes FIRST on PATH, ahead of the real nitrod --
    // it must be the one `Command::new("nitrod")` actually resolves to.
    let existing = std::env::var_os("PATH").unwrap_or_default();
    let mut paths = vec![fake_bin_dir.clone()];
    paths.extend(std::env::split_paths(&existing));
    let path = std::env::join_paths(paths).unwrap();

    let start = Instant::now();
    let output = Command::new(nitro_bin())
        .arg("run")
        .current_dir(&dir)
        .env("PATH", path)
        .output()
        .expect("nitro run should execute");
    let elapsed = start.elapsed();

    assert!(
        !output.status.success(),
        "a daemon that exits immediately must fail the run: {}",
        stdout(&output)
    );
    let err = stderr(&output);
    assert!(
        err.contains("no module named 'nitro_worker'"),
        "the daemon's own real stderr must be surfaced verbatim, not discarded: {err}"
    );
    assert!(
        !err.contains("did not become ready in time"),
        "an immediately-exited daemon must be diagnosed right away, not collapse into the \
         generic timeout message: {err}"
    );
    assert!(
        elapsed.as_secs() < 4,
        "a daemon that exits immediately must be detected right away via child.try_wait(), \
         not only after the full startup timeout -- took {elapsed:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&fake_bin_dir);
}
