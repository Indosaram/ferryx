//! Paired-host directory listing and creation for a recursive file copy.
//!
//! Listing classifies each child with `symlink_metadata`, so a symlink is reported and never
//! followed. Each page stays under the relay's 64 KiB body cap. `mkdir` creates only the named
//! directory; the caller creates parents one level at a time.

pub const PAIRED_FILE_LIST_CAPABILITY: &str = "pairedFileListV1";

pub const PAIRED_FILE_MKDIR_CAPABILITY: &str = "pairedFileMkdirV1";
