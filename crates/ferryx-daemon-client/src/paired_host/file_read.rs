//! Paired-host file read: host-side range serving and desktop-side chunked fetch into the
//! remote-file cache. The peer already holds terminal control of the host, so this adds no
//! authority beyond what the terminal grants; admission matches paste-upload.

use base64::Engine as _;

pub const PAIRED_FILE_READ_CAPABILITY: &str = "pairedFileReadV1";
