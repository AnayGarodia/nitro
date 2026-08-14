use anyhow::{Context, Result};
use nitro_core::protocol::{ClientRequest, ClientResponse};
use nitro_core::socket::check_socket_path_length;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

fn socket_path(project_path: &Path) -> PathBuf {
    project_path.join(".nitro").join("nitrod.sock")
}

/// The absolute path `nitrod` will actually bind, as opposed to whatever
/// (possibly relative) `project_path` this CLI process was given.
///
/// `nitrod`'s own `main.rs` computes its socket path from
/// `std::env::current_dir()` *after* being spawned with its cwd set to
/// `project_path` -- so the path that can actually overflow `sun_path` is
/// this absolute one, not the possibly-short relative path this process
/// might otherwise connect with. Falls back to `project_path` itself if the
/// current directory can't be read (rare enough, and not worth failing the
/// preflight check over -- the general stderr-surfacing below still catches
/// a real bind failure either way).
///
/// `project_path` is `"."` on every real invocation (`main.rs` always passes
/// `PathBuf::from(".")`), and joining that onto an absolute cwd leaves a
/// `/./` in the middle -- harmless to the OS, but it would both cost this
/// check 2 phantom bytes (falsely rejecting a path exactly at the real
/// limit) and show up verbatim in the one error message this whole feature
/// exists to keep clean. `Path::components()` normalizes away non-leading
/// `.` segments, so collecting through it here makes this measure and
/// display exactly the byte string `nitrod` itself will bind.
fn absolute_socket_path(project_path: &Path) -> PathBuf {
    let abs_project = if project_path.is_absolute() {
        project_path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(project_path))
            .unwrap_or_else(|_| project_path.to_path_buf())
    };
    let normalized: PathBuf = abs_project.components().collect();
    normalized.join(".nitro").join("nitrod.sock")
}

/// Where `nitrod`'s stderr is redirected while this CLI spawns and waits for
/// it, so a startup failure can be surfaced to the user instead of silently
/// discarded (the original gap this module existed with: stderr used to go
/// straight to `Stdio::null()`).
///
/// A real file, not a piped fd, and deliberately so: the daemon this spawns
/// is meant to keep running long after this CLI invocation exits. A piped
/// fd's read end closes when the reading (CLI) process exits; any write
/// `nitrod` made to that pipe afterwards would raise SIGPIPE/EPIPE in a
/// process that is supposed to outlive us. A plain file has no such hazard,
/// and it also means a startup failure's output survives even if this CLI
/// process is itself killed before it gets to read it back.
///
/// Overwritten (truncated) on every spawn attempt, so it always reflects the
/// most recent startup rather than growing across restarts.
fn startup_log_path(project_path: &Path) -> PathBuf {
    project_path.join(".nitro").join("nitrod-startup.log")
}

/// Reads back whatever `nitrod` has written to its startup log so far, for
/// inclusion in an error message. Best-effort: if the log can't be read
/// (e.g. it was never created because opening it failed and `ensure_daemon`
/// fell back to discarding stderr instead, or nothing has been written yet),
/// returns `None` rather than compounding one failure with another.
fn read_startup_log(project_path: &Path) -> Option<String> {
    let contents = fs::read_to_string(startup_log_path(project_path)).ok()?;
    let trimmed = contents.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// Ensures a daemon is running for this project, starting one in the background if
/// not -- the first call in a session pays this cost once, every call after in the
/// same daemon lifetime is warm.
async fn ensure_daemon(project_path: &Path) -> Result<()> {
    let sock = socket_path(project_path);
    if UnixStream::connect(&sock).await.is_ok() {
        return Ok(());
    }

    // Fail fast, before ever spawning a process, if the socket path `nitrod`
    // is about to bind cannot possibly fit in a `sockaddr_un` on this
    // platform. This is common enough (a project checked out deep enough
    // that `<project>/.nitro/nitrod.sock` alone exceeds the limit) and
    // specific enough to diagnose in advance, rather than spawning `nitrod`
    // only to have it die instantly and wait out the rest of the timeout
    // below to find out why.
    if let Err(message) = check_socket_path_length(&absolute_socket_path(project_path)) {
        anyhow::bail!(message);
    }

    if let Some(parent) = sock.parent() {
        let _ = fs::create_dir_all(parent);
    }
    // Best-effort: if the startup log can't be created (e.g. a permissions
    // problem), fall back to discarding stderr exactly as before, rather
    // than failing `ensure_daemon` over a logging problem unrelated to
    // whether the daemon itself starts.
    let stderr_target = fs::File::create(startup_log_path(project_path))
        .map(Stdio::from)
        .unwrap_or_else(|_| Stdio::null());

    // Resolution order: NITRO_NITROD (explicit override, also what tests use
    // to substitute a fake daemon), then the sibling next to this CLI binary,
    // then bare PATH. The sibling comes before PATH because the two binaries
    // ship together (same cargo-install dir, same release tarball) while
    // PATH alone breaks the moment something spawns `nitro` with a minimal
    // environment -- found live via `nitro mcp`: MCP clients exec the server
    // with their own stripped PATH, and every nitro_run answered "is nitrod
    // installed?" while both binaries sat installed side by side.
    let nitrod = std::env::var_os("NITRO_NITROD")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::current_exe()
                .ok()
                .and_then(|exe| exe.parent().map(|dir| dir.join("nitrod")))
                .filter(|candidate| candidate.exists())
        })
        .unwrap_or_else(|| PathBuf::from("nitrod"));
    let mut child = Command::new(&nitrod)
        .current_dir(project_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(stderr_target)
        .spawn()
        .with_context(|| {
            format!(
                "failed to start nitrod (tried {}) -- is it installed next to nitro or on PATH?",
                nitrod.display()
            )
        })?;

    for _ in 0..50 {
        if UnixStream::connect(&sock).await.is_ok() {
            // Success: say nothing. The startup log stays on disk, unread --
            // exactly as terse as the pre-existing happy path.
            return Ok(());
        }
        // The daemon process has already exited: no amount of further
        // waiting will make it become ready, so fail fast with whatever it
        // printed instead of waiting out the rest of the timeout only to
        // land on the same generic message anyway.
        if let Ok(Some(status)) = child.try_wait() {
            return Err(match read_startup_log(project_path) {
                Some(detail) => {
                    anyhow::anyhow!("nitrod exited immediately ({status}): {detail}")
                }
                None => {
                    anyhow::anyhow!("nitrod exited immediately ({status}) with no error output")
                }
            });
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    match read_startup_log(project_path) {
        Some(detail) => {
            anyhow::bail!("nitrod did not become ready in time -- last output: {detail}")
        }
        None => anyhow::bail!("nitrod did not become ready in time"),
    }
}

pub async fn run(
    project_path: &Path,
    base_ref: Option<&str>,
    verbose: bool,
    targets: Vec<String>,
    extra_args: Vec<String>,
    run_all: bool,
    exit_first: bool,
) -> Result<ClientResponse> {
    let request = ClientRequest::Run {
        project_path: project_path.to_string_lossy().to_string(),
        base_ref: base_ref.map(String::from),
        verbose,
        targets,
        extra_args,
        run_all,
        exit_first,
    };
    match request_once(project_path, &request).await {
        Err(e) if is_dying_daemon_handshake(&e) => {
            // `nitro stop` a moment before this call leaves a daemon that
            // still ACCEPTS one last connection while shutting down, then
            // closes it without a reply -- observed as `nitro stop; nitro run`
            // failing with "EOF while parsing a value". The dead socket file
            // is what made `ensure_daemon` believe a daemon was alive, so
            // remove it and go around exactly once: the second attempt spawns
            // a fresh daemon. One retry, not a loop -- a daemon that hangs up
            // twice in a row has a real problem the user should see.
            let _ = fs::remove_file(socket_path(project_path));
            request_once(project_path, &request).await
        }
        result => result,
    }
}

/// One complete exchange: daemon up, connect, send, read one reply line.
async fn request_once(project_path: &Path, request: &ClientRequest) -> Result<ClientResponse> {
    ensure_daemon(project_path).await?;

    let mut stream = UnixStream::connect(socket_path(project_path)).await?;
    let mut line = serde_json::to_string(request)?;
    line.push('\n');
    stream.write_all(line.as_bytes()).await?;
    stream.shutdown().await?;

    let mut reader = BufReader::new(stream);
    let mut response_line = String::new();
    reader.read_line(&mut response_line).await?;
    if response_line.trim().is_empty() {
        // The daemon accepted the connection and closed it without one byte
        // of reply. Distinguished from a serde error on a garbled reply: a
        // garbled reply is a bug to surface, an empty one is the shutdown
        // race `run` retries.
        anyhow::bail!(DAEMON_HUNG_UP);
    }
    Ok(serde_json::from_str(response_line.trim())?)
}

/// Marker message for the accepted-then-closed-without-reply handshake, plus
/// the write-side shapes of the same race (the daemon closed the connection
/// before or during our send).
const DAEMON_HUNG_UP: &str = "the daemon closed the connection without replying";

fn is_dying_daemon_handshake(error: &anyhow::Error) -> bool {
    if error.to_string() == DAEMON_HUNG_UP {
        return true;
    }
    matches!(
        error.downcast_ref::<std::io::Error>().map(|io| io.kind()),
        Some(std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::ConnectionReset)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `main.rs` always calls `ensure_daemon` with `project_path ==
    /// Path::new(".")` -- the one shape that matters in practice. Pins that
    /// `absolute_socket_path` normalizes the resulting `<cwd>/./.nitro/...`
    /// down to a plain `<cwd>/.nitro/...`, with no `/./` left in the byte
    /// count the SUN_LEN preflight check measures or the string it would
    /// show the user. Without this, the check would over-count by 2 bytes
    /// (the `/.` it should have stripped), falsely rejecting a project
    /// exactly at the real, nitrod-observed limit.
    #[test]
    fn absolute_socket_path_strips_the_dot_component_from_a_relative_project_path() {
        let cwd = std::env::current_dir().expect("cwd should be readable in a test");
        let expected = cwd.join(".nitro").join("nitrod.sock");

        let got = absolute_socket_path(Path::new("."));

        assert_eq!(
            got, expected,
            "expected no `/./` left over from joining cwd with `.`"
        );
        assert!(
            !got.to_string_lossy().contains("/./"),
            "the path handed to the SUN_LEN check must not contain a literal `/./`: {}",
            got.display()
        );
    }

    #[test]
    fn absolute_socket_path_leaves_an_already_absolute_project_path_alone() {
        let got = absolute_socket_path(Path::new("/some/absolute/project"));
        assert_eq!(
            got,
            PathBuf::from("/some/absolute/project/.nitro/nitrod.sock")
        );
    }
}
