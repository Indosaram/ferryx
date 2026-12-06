//! Soft `RLIMIT_NOFILE` raise shared by the desktop/daemon binary and the standalone
//! `ferryx-remote-helper` (which includes this file by path, so it must stay dependency-free
//! apart from `libc`).

/// Ceiling for the raised soft `RLIMIT_NOFILE`. macOS reports the hard limit as
/// `RLIM_INFINITY`, and requesting infinity back is rejected, so the raise clamps to this
/// large finite value instead.
pub const FILE_DESCRIPTOR_LIMIT_CAP: u64 = 102_400;

/// Pure target computation for the raised soft descriptor limit.
///
/// `hard` uses `u64::MAX` as the "infinity" sentinel so this stays platform-free and
/// testable without a syscall.
pub fn file_descriptor_limit_target(current: u64, hard: u64) -> u64 {
    let cap = if hard == u64::MAX {
        FILE_DESCRIPTOR_LIMIT_CAP
    } else {
        hard.min(FILE_DESCRIPTOR_LIMIT_CAP)
    };
    if current >= cap {
        current
    } else {
        cap
    }
}

/// Raises this process's soft `RLIMIT_NOFILE` to the target computed above.
///
/// macOS gives every launchd-spawned process (and every process an `sshd` session starts) a
/// soft limit of 256. A terminal daemon spends roughly three descriptors per live session (PTY
/// master, reader pipe, bridge socket), so a few dozen sessions exhaust that inherited default
/// and the next `open`/`accept`/`spawn` fails with EMFILE ("Too many open files"). That failure
/// is fatal to the daemon and to every session it owns: on 2026-09-25 a daemon died mid-write
/// of `remote_sessions.json`, and on 2026-12-06 the SSH remote helper on a Mac died the same way
/// when a client daemon upgrade reconnected ~55 panes at once. Raising the limit once at startup
/// bounds sessions by memory instead.
///
/// Returns the resulting soft limit, or `None` when the platform has no such concept.
#[cfg(unix)]
pub fn raise_file_descriptor_limit() -> Option<u64> {
    // SAFETY: `getrlimit`/`setrlimit` only read and write the `rlimit` struct passed by
    // pointer, and `RLIMIT_NOFILE` is a valid resource selector on every unix target here.
    unsafe {
        let mut limits = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut limits) != 0 {
            return None;
        }
        let hard = if limits.rlim_max == libc::RLIM_INFINITY {
            u64::MAX
        } else {
            limits.rlim_max
        };
        let target = file_descriptor_limit_target(limits.rlim_cur, hard);
        if target <= limits.rlim_cur {
            return Some(limits.rlim_cur);
        }
        let raised = libc::rlimit {
            rlim_cur: target as libc::rlim_t,
            rlim_max: limits.rlim_max,
        };
        if libc::setrlimit(libc::RLIMIT_NOFILE, &raised) != 0 {
            // Keep serving with the inherited limit rather than aborting startup; the
            // caller can still log the shortfall.
            return Some(limits.rlim_cur);
        }
        Some(target)
    }
}

#[cfg(not(unix))]
pub fn raise_file_descriptor_limit() -> Option<u64> {
    None
}
