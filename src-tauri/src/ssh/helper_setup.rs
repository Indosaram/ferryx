//! What is left of the remote helper on the desktop side, until the release after
//! `remove-ssh-remote-helper`: the [`HelperLocation`] that persisted SSH session descriptors still
//! name, and the drain that retires helpers owning no session. Remove this module in the release
//! after.

use ferryx_foundation::ipc_error::{IpcError, IpcErrorCode};
use crate::ssh::direct;
use crate::ssh::helper_runtime::hygiene::drain;
use crate::ssh::runtime::{self, RemoteEnvironment, RemoteExecutor, RemotePlatform};
use crate::ssh::SshHost;
use serde::{Deserialize, Serialize};
use std::time::Duration;

/// Where an earlier release installed a remote helper. Persisted SSH session descriptors still
/// carry it, and their bridge reconnects to that helper until the session ends.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HelperLocation {
    pub executable: String,
    pub root: String,
}

/// Budget for each drain script: the survey asks every live helper for `pty.list` (bounded per
/// helper on the host), the action waits for each stopped helper to exit.
const DRAIN_SCRIPT_TIMEOUT: Duration = Duration::from_secs(300);

/// Stops this host's remote helpers that own no session and removes their `r/<tag>/<digest>`
/// roots and unused `versions/<tag>` trees (`helper_runtime::hygiene::drain`). A helper that
/// lists any PTY, or does not answer `pty.list`, is left alone with its root.
pub(crate) async fn drain_idle_helpers_with<F, Fut>(
    env: &RemoteEnvironment,
    mut run: F,
) -> Result<drain::DrainOutcome, IpcError>
where
    F: FnMut(RemoteExecutor, String, Duration) -> Fut,
    Fut: std::future::Future<Output = Result<Vec<u8>, IpcError>>,
{
    env.platform.validate_path(&env.home)?;
    let (platform, home) = match env.platform {
        RemotePlatform::Posix => (
            drain::Platform::Posix,
            direct::quote_posix(env.home.trim_end_matches('/')),
        ),
        RemotePlatform::Windows => (
            drain::Platform::Windows,
            runtime::powershell_data(env.home.trim_end_matches(&['\\', '/'][..])),
        ),
    };
    let survey = run(
        env.executor,
        drain::survey_script(platform, &home),
        DRAIN_SCRIPT_TIMEOUT,
    )
    .await?;
    let survey = drain::parse_survey(&survey).map_err(|message| {
        IpcError::new(
            IpcErrorCode::Custom(SSH_HELPER_DRAIN_FAILED.into()),
            message,
        )
    })?;
    let plan = drain::plan(&survey, platform);
    let mut outcome = if plan.has_work() {
        drain::parse_outcome(
            &run(
                env.executor,
                drain::action_script(&plan, platform, &home),
                DRAIN_SCRIPT_TIMEOUT,
            )
            .await?,
        )
    } else {
        drain::DrainOutcome::default()
    };
    outcome.kept.extend(
        plan.kept
            .into_iter()
            .map(|(root, why)| (format!("r/{}/{}", root.tag, root.digest), why.to_string())),
    );
    Ok(outcome)
}

pub(crate) const SSH_HELPER_DRAIN_FAILED: &str = "SSH_HELPER_DRAIN_FAILED";

/// The SSH command and stdin for one drain script. The script travels on stdin, never in the
/// command line: as an `-EncodedCommand` argument the Windows survey alone (UTF-16, then base64)
/// is longer than the 8191 characters cmd.exe, the default OpenSSH shell on Windows, accepts
/// ("The command line is too long"), and a POSIX action for many roots can pass the 128 KiB a
/// single Linux argument may hold. Windows reads it with `[Console]::In`: a
/// `[Console]::OpenStandardInput()` stream never sees the end of more than 4096 bytes from Windows
/// OpenSSH (measured on maho-win, PowerShell 5.1).
fn drain_invocation(executor: RemoteExecutor, script: String) -> (String, Vec<u8>) {
    let command = match executor {
        RemoteExecutor::Sh => executor.command("sh -s"),
        RemoteExecutor::Powershell | RemoteExecutor::Pwsh => executor.command(
            "[Console]::InputEncoding = New-Object Text.UTF8Encoding($false); \
             & ([scriptblock]::Create([Console]::In.ReadToEnd()))",
        ),
    };
    (command, script.into_bytes())
}

pub(crate) async fn drain_idle_helpers(host: &SshHost) -> Result<drain::DrainOutcome, IpcError> {
    let env = runtime::detect(host).await?;
    drain_idle_helpers_with(&env, |executor, script, timeout| async move {
        let (command, input) = drain_invocation(executor, script);
        let plan = direct::ssh_plan(host, command, false)?;
        direct::bounded_output_with_stdin_limit(&plan, timeout, input, drain::OUTPUT_LIMIT).await
    })
    .await
}

#[cfg(all(test, feature = "desktop"))]
#[path = "helper_setup_tests.rs"]
mod tests;
