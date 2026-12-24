//! Paired-host file write: one regular file at a caller-chosen path.
//!
//! Each chunk is at most 32 KiB raw so the base64 JSON body stays under the relay's
//! 64 KiB forwarded-body cap. A retried chunk overwrites the same offset. The chunk
//! that finishes the declared length renames a staging file over the destination and
//! leaves a receipt in the daemon's runtime directory, never in the user's directory, so a
//! retried final chunk whose staging file is gone can be answered.

use base64::Engine as _;

pub const PAIRED_FILE_WRITE_CAPABILITY: &str = "pairedFileWriteV1";
