pub use ferryx_daemon::daemon::keeper_client::*;

use crate::daemon::crash_supervisor::KEEPER_SOCKET_NAME;
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine as _;
use parking_lot::{Condvar, Mutex};
use serde_json::{json, Map, Value};
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

mod tests;
