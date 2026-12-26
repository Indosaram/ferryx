//! The final release of a bot this machine stopped running, kept until the relay answered it.
//!
//! A clean stop, an unhost and a switch end with a final checkpoint that only the lease release
//! tells the relay about. Without that release the row keeps naming an older checkpoint, which no
//! machine serves any more, and nobody else can take the bot. So the release is written down
//! before it is first sent and sent again until the relay answers, across restarts:
//!
//! - an answer, a refusal included, ends it: the relay ignores a release whose fence moved on or
//!   whose bot is gone;
//! - a grant to this machine, or a hub started here without one, ends it too: the bot runs here
//!   again, past that checkpoint.
//!
//! One file per bot, beside the bot's lease file.
use std::path::{Path, PathBuf};

use ferryx_hub::supervisor_home::SupervisorId;
use serde::{Deserialize, Serialize};

use crate::account::supervisor_lease::{LeaseError, SUPERVISOR_UNKNOWN};
use crate::daemon::supervisor_lease_client::LeaseTransport;
use crate::remote::protocol::{
    SupervisorLeaseAck, SupervisorLeaseOutcome, SupervisorLeaseRelease, SupervisorLeaseRequest,
};

const PREFIX: &str = "supervisor-final-release-";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FinalRelease {
    pub supervisor_id: SupervisorId,
    pub fence: u64,
    pub checkpoint_id: String,
}

/// Orders a kept release against an acquire of the same bot. The relay renews the same fence for
/// a machine that takes its own bot back, so a release sent earlier and recorded later would end
/// the new hold.
static SENDING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn path_in(dir: &Path, bot: &SupervisorId) -> PathBuf {
    dir.join(format!("{PREFIX}{bot}.json"))
}

/// Keeps `release` until the relay answers it. Written before the release is sent.
pub async fn keep(release: FinalRelease) -> Result<(), String> {
    let dir = crate::remote::auth::canonical_remote_dir()
        .ok_or("the Ferryx data directory cannot be resolved")?;
    ferryx_foundation::blocking::run_blocking(move || {
        let path = path_in(&dir, &release.supervisor_id);
        ferryx_foundation::remote_paths::write_private_json_unlocked(&path, &release)
            .map_err(|error| ferryx_foundation::ipc_error::IpcError::internal(error.to_string()))
    })
    .await
    .map_err(|error| error.message)
}

/// The release of `bot` the relay has not answered yet; the error says why the file that keeps it
/// cannot be used.
pub async fn kept(bot: &SupervisorId) -> Result<Option<FinalRelease>, String> {
    let Some(dir) = crate::remote::auth::canonical_remote_dir() else {
        return Ok(None);
    };
    read(&path_in(&dir, bot)).await
}

/// An unreadable file stays: the next final release of its bot replaces it, and a hub started here
/// drops it.
async fn read(path: &Path) -> Result<Option<FinalRelease>, String> {
    let read = match tokio::fs::read(path).await {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|error| error.to_string()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.to_string()),
    };
    read.map_err(|error| {
        tracing::warn!(%error, path = %path.display(), "a kept supervisor release cannot be read");
        format!("{}: {error}", path.display())
    })
}

/// This machine runs `bot` again: what it kept is no longer the bot's final state.
pub async fn withdraw(bot: &SupervisorId) {
    let file = crate::remote::auth::canonical_remote_dir().map(|dir| path_in(&dir, bot));
    if let Some(kept) = KeptBeside::hold(file.as_deref(), bot).await {
        forget(&kept.path).await;
    }
}

async fn forget(path: &Path) {
    if let Err(error) = tokio::fs::remove_file(path).await {
        if error.kind() != std::io::ErrorKind::NotFound {
            tracing::warn!(%error, path = %path.display(), "a settled supervisor release was not removed");
        }
    }
    #[cfg(any(test, feature = "test-support"))]
    FORGOTTEN.with(|forgotten| forgotten.notify_one());
}

// Signalled when a kept release was dropped; one per test thread.
#[cfg(any(test, feature = "test-support"))]
thread_local! {
    pub static FORGOTTEN: std::sync::Arc<tokio::sync::Notify> =
        std::sync::Arc::default();
}

/// Whether the relay's answer to a release ends it. An unavailable relay (a read-only standby)
/// and any refusal that is not about this hold are asked again.
fn settles(ack: &SupervisorLeaseAck) -> bool {
    match ack.outcome {
        SupervisorLeaseOutcome::Released => true,
        SupervisorLeaseOutcome::Refused => ack
            .reason_code
            .as_deref()
            .is_some_and(|code| code == LeaseError::NotHolder.code() || code == SUPERVISOR_UNKNOWN),
        _ => false,
    }
}

/// The kept release of the bot whose lease a client drives, found beside its lease file.
pub struct KeptBeside {
    path: PathBuf,
    /// Held while the client's own request is under way; see [`SENDING`].
    _sending: tokio::sync::MutexGuard<'static, ()>,
}

impl KeptBeside {
    /// `None` when nothing is kept: then nobody sends a release beside the client either.
    pub async fn hold(lease_file: Option<&Path>, bot: &SupervisorId) -> Option<Self> {
        let path = path_in(lease_file?.parent()?, bot);
        tokio::fs::try_exists(&path)
            .await
            .unwrap_or(false)
            .then_some(())?;
        Some(Self {
            path,
            _sending: SENDING.lock().await,
        })
    }

    /// The client's release was answered.
    pub async fn answered(self, ack: &SupervisorLeaseAck) {
        if settles(ack) {
            forget(&self.path).await;
        }
    }

    /// The relay granted this machine the lease: it runs the bot again.
    pub async fn granted(self) {
        forget(&self.path).await;
    }
}

/// Sends every kept release over `relay`. False when one still waits for an answer.
pub async fn send_kept(relay: &dyn LeaseTransport) -> bool {
    let Some(dir) = crate::remote::auth::canonical_remote_dir() else {
        return true;
    };
    let mut settled = true;
    for path in kept_files(&dir).await {
        let _sending = SENDING.lock().await;
        // Read under the lock: a grant may have ended it meanwhile.
        // One damaged file does not hold the others back.
        let Ok(Some(release)) = read(&path).await else {
            continue;
        };
        let bot = &release.supervisor_id;
        let bots = relay.bots_capable();
        if !bots && !bot.is_default() {
            settled = false;
            continue;
        }
        let request = SupervisorLeaseRequest::SupervisorLeaseRelease(SupervisorLeaseRelease {
            request_id: uuid::Uuid::new_v4().simple().to_string(),
            supervisor_id: bots.then(|| bot.to_string()),
            fence: release.fence,
            checkpoint_id: Some(release.checkpoint_id.clone()),
            reserved_for: None,
        });
        match relay.call(request).await {
            Ok(ack) if settles(&ack) => {
                tracing::info!(%bot, outcome = ?ack.outcome, reason = ?ack.reason_code, "the kept final release was answered");
                forget(&path).await;
            }
            Ok(ack) => {
                settled = false;
                tracing::warn!(%bot, outcome = ?ack.outcome, reason = ?ack.reason_code, "the final release waits for the relay");
            }
            Err(error) => {
                settled = false;
                tracing::debug!(%bot, "the final release was not answered: {error}");
            }
        }
    }
    settled
}

async fn kept_files(dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let Ok(mut entries) = tokio::fs::read_dir(dir).await else {
        return files;
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        let name = entry.file_name();
        if name
            .to_str()
            .is_some_and(|name| name.starts_with(PREFIX) && name.ends_with(".json"))
        {
            files.push(entry.path());
        }
    }
    files
}
