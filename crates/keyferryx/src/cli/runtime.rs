//! Local runtime commands: the daemon and the bounded presence helper.

use std::ffi::{OsStr, OsString};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::process::ExitCode;

use super::{Error, HelperArgs};

/// Seam used to keep the daemon runtime testable from library callers.
///
/// The daemon runs on the caller's Tokio runtime. CLI dispatch already executes
/// inside one, and a nested `block_on` would panic before the broker starts.
pub trait DaemonRuntime: Send + Sync {
    /// Runs the broker until a shutdown signal arrives.
    ///
    /// # Errors
    /// Returns startup or shutdown failures.
    fn run(
        &self,
        home: Option<PathBuf>,
    ) -> Pin<Box<dyn Future<Output = Result<(), Error>> + Send + '_>>;
}

/// Uses the real daemon implementation from this crate.
#[derive(Clone, Copy, Debug, Default)]
pub struct NativeDaemon;

impl DaemonRuntime for NativeDaemon {
    fn run(
        &self,
        home: Option<PathBuf>,
    ) -> Pin<Box<dyn Future<Output = Result<(), Error>> + Send + '_>> {
        Box::pin(async move {
            let home = home.or_else(|| super::home().ok()).ok_or_else(|| {
                Error::Usage("provide --home or KEYFERRYX_HOME for daemon".into())
            })?;
            crate::daemon::run(home)
                .await
                .map_err(|error| Error::Broker(format!("daemon failed: {error}")))
        })
    }
}

/// Runs the one-decision presence helper with the binary's exact protocol.
pub fn presence_helper(args: &HelperArgs) -> ExitCode {
    let reason = OsString::from(&args.reason);
    let timeout = OsString::from(&args.timeout);
    let arguments = [
        OsStr::new("--reason"),
        reason.as_os_str(),
        OsStr::new("--timeout"),
        timeout.as_os_str(),
    ];
    crate::presence_helper::run(&arguments)
}
