//! Windows, and every target without a wired copy-on-write primitive: hydration always takes the
//! streaming copy path and reports `CopyFallback`. ReFS block cloning
//! (`FSCTL_DUPLICATE_EXTENTS_TO_FILE`) is not wired; the copy is the honest default.

use std::io;
use std::path::Path;

use super::HydrationMethod;

pub(super) const COW_METHOD: Option<HydrationMethod> = None;
pub(super) const SUPPORTS_DIR_CLONE: bool = false;

pub(super) fn clone_dir(_source: &Path, _target: &Path) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "directory cloning is not supported on this platform",
    ))
}

pub(super) fn clone_file(_source: &Path, _target: &Path) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "copy-on-write cloning is not available on this platform",
    ))
}

pub(super) fn is_cow_unsupported(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::Unsupported
}
