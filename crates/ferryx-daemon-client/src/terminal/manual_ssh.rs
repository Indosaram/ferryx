//! Detects an interactive `ssh` the user typed by hand inside a daemon-owned local PTY.
//!
//! Ownership comes only from this session's own terminal: the PTY foreground process group
//! (`tcgetpgrp`) and the true argv of the processes in it (`KERN_PROCARGS2` on macOS,
//! `/proc/<pid>/cmdline` on Linux). Flattened `ps` args lose quoting and spaces, so they are
//! never used. Agent detection (`foreground.rs`) is intentionally untouched.

use serde::Deserialize;
use serde::Serialize;

/// The detected foreground SSH client. Compared field-for-field before and after an upload,
/// so an ssh that exited or was replaced mid-transfer never yields a path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ManualSshProcess {
    pub pid: u32,
    pub foreground_group: u32,
    pub argv: Vec<String>,
    /// The binary the kernel actually executed; argv[0] may be a bare or relative name that
    /// the GUI's PATH/cwd would resolve to a different ssh.
    pub executable: Option<String>,
    pub cwd: Option<String>,
}

pub const CODE_AMBIGUOUS: &str = "MANUAL_SSH_AMBIGUOUS";

pub const CODE_UNSUPPORTED: &str = "MANUAL_SSH_UNSUPPORTED";

pub const CODE_CHANGED: &str = "MANUAL_SSH_CHANGED";

/// Inspection itself failed (syscall/snapshot error); distinct from an old daemon's uncoded error.
pub const CODE_IO: &str = "MANUAL_SSH_IO";
