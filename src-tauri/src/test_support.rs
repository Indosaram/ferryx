//! Test-only helpers shared across suites.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// Every lib test runs under a throwaway home; see the module.
#[path = "../tests/support/hermetic_home.rs"]
pub(crate) mod hermetic_home;

pub(crate) fn ferryx_cli_binary() -> &'static Path {
    static CLI: OnceLock<PathBuf> = OnceLock::new();
    CLI.get_or_init(|| {
        let exe = std::env::current_exe().expect("test executable path");
        let binary = std::env::var_os("CARGO_BIN_EXE_ferryx-cli")
            .map(PathBuf::from)
            .or_else(|| cli_next_to_test(&exe))
            .expect("unknown Cargo test layout: pass the Cargo-built CLI in CARGO_BIN_EXE_ferryx-cli");
        assert!(binary.is_file(), "missing {}: run cargo test --lib --test cli_help_version to build the CLI for this profile", binary.display());
        binary
    })
}

/// Whether this process is held to file mode bits, so a test can provoke an I/O fault with `chmod`.
///
/// Root (any process with `CAP_DAC_OVERRIDE`) reads, lists and writes paths whose mode denies it,
/// so the fault such a test asserts never happens there and the product correctly succeeds. This is
/// measured rather than inferred from the uid: a root that dropped the capability in a container is
/// still held to the modes. Both kinds of denial the tests use are probed - a create in a `0o500`
/// directory and a listing of a `0o000` directory - and the answer is `true` only if both are
/// refused; a host that refuses just one makes the dependent tests fail loudly, never pass blindly.
#[cfg(unix)]
pub(crate) fn file_modes_are_enforced() -> bool {
    use std::os::unix::fs::PermissionsExt;
    static ENFORCED: OnceLock<bool> = OnceLock::new();
    *ENFORCED.get_or_init(|| {
        let probe = tempfile::tempdir().expect("mode probe tempdir");
        let dir = probe.path().join("probe");
        std::fs::create_dir(&dir).expect("mode probe dir");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o500)).expect("chmod 0500");
        let write_denied = std::fs::File::create(dir.join("file")).is_err();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o000)).expect("chmod 0000");
        let list_denied = std::fs::read_dir(&dir).is_err();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).expect("chmod 0700");
        write_denied && list_denied
    })
}

/// Leaves a socket node at `path` that nobody listens on, as an exited daemon leaves behind.
///
/// The socket is bound but never put into the listening state. Binding a `UnixListener` and
/// dropping it is not the same: it listens from the bind, and a parallel test's `fork` inherits
/// that descriptor until the child execs, so the socket keeps accepting connections after the drop.
/// A liveness probe that runs in that window connects instead of being refused, and the next write
/// fails with `EPIPE` once the child execs (the same inherited-descriptor class as
/// [`stage_executable`]). A socket that never listened refuses every connect wherever its
/// descriptor is.
#[cfg(unix)]
pub(crate) fn stale_unix_socket(path: &Path) {
    use std::os::unix::ffi::OsStrExt;
    // SAFETY: `sockaddr_un` is plain old data; all-zero bytes are a valid (empty) address.
    let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    let bytes = path.as_os_str().as_bytes();
    assert!(
        bytes.len() < address.sun_path.len(),
        "socket path too long: {}",
        path.display()
    );
    address.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (slot, byte) in address.sun_path.iter_mut().zip(bytes) {
        *slot = *byte as libc::c_char;
    }
    // SAFETY: a plain syscall with constant arguments; the result is checked before use.
    let fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0) };
    assert!(fd >= 0, "socket: {}", std::io::Error::last_os_error());
    // SAFETY: `address` is a valid, NUL-terminated `sockaddr_un` that outlives the call, and the
    // length passed is its size.
    let bound = unsafe {
        libc::bind(
            fd,
            std::ptr::addr_of!(address).cast::<libc::sockaddr>(),
            std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t,
        )
    };
    let error = std::io::Error::last_os_error();
    // SAFETY: `fd` is the descriptor `socket` returned above and nothing else owns it.
    unsafe { libc::close(fd) };
    assert_eq!(bound, 0, "bind {}: {error}", path.display());
}

fn cli_next_to_test(exe: &Path) -> Option<PathBuf> {
    let dir = exe.parent()?;
    let profile = if dir.ends_with("deps") {
        dir.parent()?
    } else {
        if !dir.ends_with("out") {
            return None;
        }
        let build = dir.ancestors().nth(3)?;
        if !build.ends_with("build") {
            return None;
        }
        build.parent()?
    };
    Some(profile.join(format!("ferryx-cli{}", std::env::consts::EXE_SUFFIX)))
}

/// Stages an executable at `destination` without this process ever holding a
/// write descriptor on it and without sharing an inode with `source`.
///
/// `std::fs::copy` creates the target in-process. It closes that descriptor
/// before returning, but a parallel test's `fork` can inherit it while it is
/// open; until the inheriting child execs, the inode has an open-for-write
/// descriptor, and `exec(destination)` fails with `ETXTBSY` ("Text file busy",
/// `ExecutableFileBusy`). The flake therefore tracks machine load and thread
/// count rather than the code under test, and closing the descriptor on our
/// side cannot fix it: the one that blocks the exec lives in another process.
///
/// Always staging through a short-lived child `cp` process both prevents any
/// concurrent fork of this process from inheriting a write descriptor AND keeps
/// the staged destination on its own inode, so a test that `chmod`s or mutates
/// `destination` can never alter a shared Cargo build artifact.
#[cfg(unix)]
pub(crate) fn stage_executable(source: &Path, destination: &Path) {
    use std::os::unix::fs::PermissionsExt;

    // `sh -c 'script' name "$1" "$2"`: `name` becomes $0 and the paths arrive as
    // positional parameters, so nothing in them is parsed as shell syntax.
    let status = std::process::Command::new("sh")
        .arg("-c")
        .arg("cp \"$1\" \"$2\"")
        .arg("stage-executable")
        .arg(source)
        .arg(destination)
        .status()
        .unwrap_or_else(|error| {
            panic!(
                "stage {} -> {}: spawn cp: {error}",
                source.display(),
                destination.display()
            )
        });
    assert!(
        status.success(),
        "stage {} -> {}: cp exited with {status}",
        source.display(),
        destination.display()
    );
    let mode = std::fs::metadata(source)
        .unwrap_or_else(|error| panic!("stat {}: {error}", source.display()))
        .permissions()
        .mode()
        & 0o777;
    std::fs::set_permissions(destination, std::fs::Permissions::from_mode(mode))
        .unwrap_or_else(|error| panic!("chmod {}: {error}", destination.display()));
}

/// A menu as an agent's TUI redraws it while arrow keys move its highlight: entry `k` is `screen`
/// with its `marker` moved `k + 1` rows down `rows`, the drawn labels of its options in order.
/// `screen` must draw the marker, one column wide, on `rows[0]`.
pub(crate) fn highlight_moved_down(screen: &str, marker: char, rows: &[&str]) -> Vec<String> {
    let blank = "  ";
    let mut frame = screen.to_string();
    rows.windows(2)
        .map(|pair| {
            let (from, to) = (pair[0], pair[1]);
            let left = frame.replacen(&format!("{marker} {from}"), &format!("{blank}{from}"), 1);
            assert_ne!(left, frame, "the highlight is drawn on {from:?}");
            let landed = left.replacen(&format!("{blank}{to}"), &format!("{marker} {to}"), 1);
            assert_ne!(landed, left, "the row {to:?} is drawn unhighlighted");
            frame = landed;
            frame.clone()
        })
        .collect()
}

/// The screen a pane shows once `writes` reached it: each Down moves the highlight one frame on,
/// each Up one back, within the frames `moved` draws (see [highlight_moved_down]).
pub(crate) fn screen_after_moves(screen: &[u8], moved: &[Vec<u8>], writes: &[Vec<u8>]) -> Vec<u8> {
    let row = writes
        .iter()
        .fold(0usize, |row, write| match write.as_slice() {
            b"\x1b[B" => (row + 1).min(moved.len()),
            b"\x1b[A" => row.saturating_sub(1),
            _ => row,
        });
    row.checked_sub(1)
        .map_or_else(|| screen.to_vec(), |index| moved[index].clone())
}

/// The hub sequence a fake pane's history ends at once `writes` reached it. A live pane's output
/// advances its sequence every time it redraws for a key, and the reference screen cache trusts an
/// unchanged sequence to mean an unchanged screen, so a fake that redraws must advance it too.
pub(crate) fn pane_end_sequence(writes: &[Vec<u8>]) -> u64 {
    1 + writes.len() as u64
}

/// Removes a fixture root. A dropped owner's background writers can still add a file while the
/// tree is being removed, so a directory found non-empty again is removed again, for up to 10 s.
pub(crate) fn remove_root(root: tempfile::TempDir) -> std::io::Result<()> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        match std::fs::remove_dir_all(root.path()) {
            Err(error)
                if error.kind() == std::io::ErrorKind::DirectoryNotEmpty
                    && std::time::Instant::now() < deadline =>
            {
                std::thread::yield_now();
            }
            result => return result,
        }
    }
}

/// A pane program that runs as `mhc`: `cat` under that name prints a marker, then idles on the PTY.
///
/// A spawn returns once the child's exec is under way, which on Linux is before the new argv is
/// in place: the process table then shows `[comm]` and the owner walk proves nothing. The marker
/// is written by the program itself, so reading it is proof the walk can see `mhc`.
#[cfg(unix)]
pub(crate) fn mhc_command(bin: &std::path::Path) -> portable_pty::CommandBuilder {
    let marker = bin.join("running");
    std::fs::write(&marker, MHC_RUNNING).unwrap();
    let mhc = bin.join("mhc");
    std::os::unix::fs::symlink("/bin/cat", &mhc).unwrap();
    let mut command = portable_pty::CommandBuilder::new(&mhc);
    command.arg(&marker);
    command.arg("-");
    command
}

#[cfg(unix)]
const MHC_RUNNING: &str = "mhc-pane-running";

#[cfg(unix)]
pub(crate) async fn await_mhc_running(server: &crate::daemon::DaemonServer, session_id: &str) {
    let (mut output, mut live) = server
        .terminal_service()
        .output_hub()
        .observe_for_test(session_id)
        .expect("the pane publishes output");
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        while !output
            .windows(MHC_RUNNING.len())
            .any(|window| window == MHC_RUNNING.as_bytes())
        {
            let chunk = live.recv().await.expect("the pane stays open");
            output.extend_from_slice(&chunk.bytes);
        }
    })
    .await
    .expect("the pane runs mhc");
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_layout(exe: &str, profile: &str) {
        let cli = Path::new(profile).join(format!("ferryx-cli{}", std::env::consts::EXE_SUFFIX));
        assert_eq!(cli_next_to_test(Path::new(exe)), Some(cli));
    }

    /// Without the pre-`main` hook the suite reads the machine's own `~/.ferryx`.
    #[test]
    fn lib_tests_never_resolve_the_real_ferryx_data() {
        let dir = ferryx_foundation::remote_paths::resolve_canonical_remote_dir(|key| {
            (key != "FERRYX_DATA_DIR")
                .then(|| std::env::var_os(key))
                .flatten()
        })
        .unwrap();
        assert!(dir.starts_with(std::env::temp_dir()), "{}", dir.display());
    }

    #[test]
    fn native_debug_reuses_the_existing_target_root() {
        assert_layout("target/debug/deps/tests", "target/debug");
    }

    #[test]
    fn cargo_build_tree_does_not_treat_the_fingerprint_as_a_profile() {
        assert_layout(
            "shared/triple/debug/build/ferryx/3c561bacd2034271/out/tests",
            "shared/triple/debug",
        );
    }

    #[test]
    fn explicit_target_does_not_nest_or_rebuild_as_host() {
        assert_layout(
            "target/aarch64-apple-darwin/debug/deps/tests",
            "target/aarch64-apple-darwin/debug",
        );
    }

    #[test]
    fn explicit_release_preserves_profile_and_binary_location() {
        assert_layout(
            "shared/aarch64-apple-darwin/release/deps/tests",
            "shared/aarch64-apple-darwin/release",
        );
    }

    #[test]
    fn custom_profile_and_target_directory_names_are_not_guessed_as_triples() {
        assert_layout("my-target-dir/custom/deps/tests", "my-target-dir/custom");
        assert!(cli_next_to_test(Path::new("foreign/custom/out/tests")).is_none());
    }

    /// The probe must agree with the uid in the common cases: a normal user is held to modes, and
    /// a root with its default capabilities is not. A root without `CAP_DAC_OVERRIDE` is left to
    /// the probe alone.
    #[cfg(unix)]
    #[test]
    fn file_mode_probe_matches_the_effective_user() {
        // SAFETY: geteuid has no arguments, pointers, or caller preconditions.
        let euid = unsafe { libc::geteuid() };
        if euid != 0 {
            assert!(
                file_modes_are_enforced(),
                "uid {euid} must be held to file modes"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn stage_executable_does_not_share_inode_with_source() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let dir = tempfile::tempdir().expect("tempdir");
        let src = dir.path().join("src-bin");
        let dst = dir.path().join("dst-bin");
        std::fs::write(&src, b"#!/bin/sh\nexit 0\n").expect("write src");
        std::fs::set_permissions(&src, std::fs::Permissions::from_mode(0o755)).expect("chmod src");

        stage_executable(&src, &dst);

        let src_meta = std::fs::metadata(&src).expect("stat src");
        let dst_meta = std::fs::metadata(&dst).expect("stat dst");
        assert_ne!(
            (src_meta.dev(), src_meta.ino()),
            (dst_meta.dev(), dst_meta.ino()),
            "staged copy must not hard-link the source build artifact"
        );
        assert_eq!(dst_meta.permissions().mode() & 0o777, 0o755);
    }
}
