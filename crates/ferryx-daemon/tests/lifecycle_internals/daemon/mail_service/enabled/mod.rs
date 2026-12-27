pub use ferryx_daemon::daemon::mail_service::enabled::*;

use super::*;
use crate::browser::vault::keystore::{self, KeyStore};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

mod tests;
