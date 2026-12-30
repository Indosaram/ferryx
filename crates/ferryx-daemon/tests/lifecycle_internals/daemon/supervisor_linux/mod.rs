pub use ferryx_daemon::daemon::supervisor::{BootStart, BootStartState};
pub use ferryx_daemon::daemon::supervisor_linux::*;

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::Write as _;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::os::unix::net::UnixDatagram;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

mod tests;
