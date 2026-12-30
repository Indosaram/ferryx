//! Linux: `ioctl(FICLONE)` reflinks a file on Btrfs, XFS (reflink=1), bcachefs and similar.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::path::Path;

use super::HydrationMethod;

pub(super) const COW_METHOD: Option<HydrationMethod> = Some(HydrationMethod::Reflink);
pub(super) const SUPPORTS_DIR_CLONE: bool = false;

pub(super) fn clone_dir(_source: &Path, _target: &Path) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "directory cloning is not supported on this platform",
    ))
}

// <linux/fs.h>: _IOW(0x94, 9, int). The request parameter is `c_ulong` on glibc and `c_int` on
// musl; the value fits both.
const FICLONE: u32 = 0x4004_9409;

/// Reflinks `source` into a new `target`; on any failure the half-created `target` is removed.
pub(super) fn clone_file(source: &Path, target: &Path) -> io::Result<()> {
    let input = File::open(source)?;
    let output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(target)?;
    // SAFETY: both descriptors are open for the duration of the call; FICLONE takes the source
    // descriptor as its only argument.
    let status = unsafe { libc::ioctl(output.as_raw_fd(), FICLONE as _, input.as_raw_fd()) };
    let result = if status == 0 {
        input
            .metadata()
            .and_then(|meta| fs::set_permissions(target, meta.permissions()))
    } else {
        Err(io::Error::last_os_error())
    };
    drop(output);
    if result.is_err() {
        let _ = fs::remove_file(target);
    }
    result
}

/// File systems without reflink answer `EOPNOTSUPP` (ext4), `EINVAL` or `ENOTTY` (tmpfs, overlay),
/// a clone across mounts `EXDEV`, and kernels without the ioctl `ENOSYS`.
pub(super) fn is_cow_unsupported(error: &io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(libc::EOPNOTSUPP | libc::EXDEV | libc::EINVAL | libc::ENOSYS | libc::ENOTTY)
    )
}
