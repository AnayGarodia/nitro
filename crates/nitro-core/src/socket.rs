//! Unix domain socket path validation.
//!
//! Shared between `nitro-cli` (which spawns `nitrod` and wants to fail fast,
//! before ever spawning the process, if the socket path it is about to hand
//! to `nitrod` cannot possibly bind) and `nitrod` itself (which must reject
//! the same condition even when started directly, without going through the
//! CLI -- e.g. by a test harness, or a user running `nitrod` by hand). A
//! single shared check keeps both call sites' idea of "too long" from
//! drifting apart.
//!
//! The limit comes from the kernel's `struct sockaddr_un { ... char
//! sun_path[N]; }`: a path (plus its mandatory NUL terminator) that doesn't
//! fit in `sun_path` can never be bound or connected to, on any platform.
//! Hit for real on macOS with nothing more exotic than a long project
//! directory name -- `nitrod` binds a socket under
//! `<project>/.nitro/nitrod.sock`, and a sufficiently nested checkout (e.g.
//! deep inside `~/Desktop/Projects/...`) can exceed the limit on its own.
//! Without this check, that failure surfaces only as a generic
//! `Error: path must be shorter than SUN_LEN` from the OS, discarded
//! entirely if nothing is listening for the failing process's stderr -- see
//! `nitro-cli`'s `daemon.rs` for the surfacing half of this fix.

use std::path::Path;

/// Maximum length, in bytes (NOT including the mandatory NUL terminator),
/// that a Unix domain socket path can have on this build's target platform,
/// per the kernel's `struct sockaddr_un`'s `sun_path` field.
///
/// - macOS (`<sys/un.h>`, verified directly against the SDK header):
///   `sun_path` is a 104-byte array, i.e. `char sun_path[104]` -- so 103
///   usable bytes once the terminator is accounted for.
/// - Linux (`<linux/un.h>`): `sun_path` is a 108-byte array -- 107 usable
///   bytes.
/// - Any other Unix target this workspace does not explicitly build for
///   falls back to the smaller (macOS) number, so the check still fires
///   rather than silently letting through a path the real platform might
///   still reject.
#[cfg(target_os = "linux")]
pub const MAX_SOCKET_PATH_BYTES: usize = 107;
#[cfg(not(target_os = "linux"))]
pub const MAX_SOCKET_PATH_BYTES: usize = 103;

/// Checks `path`'s length, in bytes, against [`MAX_SOCKET_PATH_BYTES`].
///
/// Byte length, not `str` character count: `sun_path` is a raw byte buffer,
/// and a path containing multi-byte UTF-8 characters could be short in
/// characters but still too long in bytes.
///
/// Returns `Err` with a message that names the actual byte count, the
/// platform's limit, and the path itself, so a caller can hand it straight
/// to the user without further formatting.
pub fn check_socket_path_length(path: &Path) -> Result<(), String> {
    let len = path_byte_len(path);
    if len > MAX_SOCKET_PATH_BYTES {
        return Err(format!(
            "project path too long for a Unix socket (socket path is {len} bytes: `{}`; \
             this platform's limit is {MAX_SOCKET_PATH_BYTES} bytes) -- try a shorter path",
            path.display()
        ));
    }
    Ok(())
}

#[cfg(unix)]
fn path_byte_len(path: &Path) -> usize {
    use std::os::unix::ffi::OsStrExt;
    path.as_os_str().as_bytes().len()
}

#[cfg(not(unix))]
fn path_byte_len(path: &Path) -> usize {
    // Unix domain sockets are a Unix concept; this workspace's daemon only
    // ever runs on Unix targets, but keep this total rather than gated so a
    // non-Unix build still compiles.
    path.to_string_lossy().len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_short_path_passes() {
        assert!(check_socket_path_length(Path::new("/tmp/proj/.nitro/nitrod.sock")).is_ok());
    }

    #[test]
    fn a_path_at_exactly_the_limit_passes() {
        // MAX_SOCKET_PATH_BYTES bytes exactly must still fit -- the limit is a
        // usable-bytes count, and "usable bytes" means bytes that fit,
        // inclusive.
        let padding = "a".repeat(MAX_SOCKET_PATH_BYTES - "/.sock".len());
        let path = format!("/{padding}.sock");
        assert_eq!(path.len(), MAX_SOCKET_PATH_BYTES);
        assert!(check_socket_path_length(Path::new(&path)).is_ok());
    }

    #[test]
    fn a_path_one_byte_over_the_limit_fails_with_an_actionable_message() {
        let padding = "a".repeat(MAX_SOCKET_PATH_BYTES - "/.sock".len() + 1);
        let path = format!("/{padding}.sock");
        assert_eq!(path.len(), MAX_SOCKET_PATH_BYTES + 1);
        let err = check_socket_path_length(Path::new(&path))
            .expect_err("a path one byte over the limit must be rejected");
        assert!(
            err.contains("too long"),
            "expected an explanatory message, got: {err}"
        );
        assert!(
            err.contains(&MAX_SOCKET_PATH_BYTES.to_string()),
            "expected the message to name the actual platform limit: {err}"
        );
        assert!(
            err.to_lowercase().contains("shorter path"),
            "expected the message to suggest the fix, got: {err}"
        );
    }

    #[test]
    fn a_multi_byte_utf8_path_is_measured_in_bytes_not_characters() {
        // Each 'é' is 2 bytes in UTF-8 but 1 `char`; a path that looks short
        // by character count can still be too long in the bytes that
        // actually go into `sun_path`.
        let chars_needed = MAX_SOCKET_PATH_BYTES; // 2 bytes each -> definitely over the byte limit
        let padding: String = "é".repeat(chars_needed);
        let path = format!("/{padding}");
        assert!(
            path.chars().count() < path.len(),
            "test setup sanity: the multi-byte characters must make byte length exceed char length"
        );
        assert!(check_socket_path_length(Path::new(&path)).is_err());
    }
}
