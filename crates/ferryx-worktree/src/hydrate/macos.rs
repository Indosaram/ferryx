//! macOS: APFS `clonefile(2)` clones a file without copying its blocks.

use std::ffi::CString;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use super::HydrationMethod;

pub(super) const COW_METHOD: Option<HydrationMethod> = Some(HydrationMethod::Clonefile);
pub(super) const SUPPORTS_DIR_CLONE: bool = true;

// <sys/clonefile.h>: never follow a symlink at `src`; do not copy ownership (relevant as root).
const CLONE_NOFOLLOW: u32 = 0x0001;
const CLONE_NOOWNERCOPY: u32 = 0x0002;

/// Clones `source` to `target`, which must not exist. `clonefile` is atomic: a failure leaves
/// nothing at `target`.
pub(super) fn clone_file(source: &Path, target: &Path) -> io::Result<()> {
    let source = c_path(source)?;
    let target = c_path(target)?;
    // SAFETY: both pointers are valid NUL-terminated C strings that outlive the call.
    let status = unsafe {
        libc::clonefile(
            source.as_ptr(),
            target.as_ptr(),
            CLONE_NOFOLLOW | CLONE_NOOWNERCOPY,
        )
    };
    if status == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Clones an entire directory tree on APFS in a single atomic `clonefile(2)` syscall.
/// `target` must not exist.
pub(super) fn clone_dir(source: &Path, target: &Path) -> io::Result<()> {
    clone_file(source, target)
}

/// Non-APFS volumes report `ENOTSUP`, a clone across volumes `EXDEV`.
pub(super) fn is_cow_unsupported(error: &io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(libc::ENOTSUP | libc::EOPNOTSUPP | libc::EXDEV | libc::EINVAL)
    )
}

fn c_path(path: &Path) -> io::Result<CString> {
    CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains a NUL byte"))
}
