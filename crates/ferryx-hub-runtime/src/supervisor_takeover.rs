//! What a bot's hub database on this machine is to the hold of its lease: the durable record of a
//! takeover.
//!
//! A grant can oblige this machine to import the state the relay recorded before its hub runs. Until
//! that is done, its own database is an older copy, and a checkpoint of it would replace the bot's
//! newest state everywhere. So the obligation is written before the grant is acted on, and only the
//! takeover path ends it, once the hub is open on the imported state or on purpose on this machine's
//! own copy. Every publish asks the record
//! ([`crate::supervisor_checkpoint::CheckpointState::publish_from`]).
//!
//! One file per bot, beside the bot's lease file. No file: nothing was ever taken over here.
use std::path::{Path, PathBuf};

use ferryx_hub::supervisor_home::SupervisorId;
use serde::{Deserialize, Serialize};

use crate::supervisor_checkpoint::Trouble;

const PREFIX: &str = "supervisor-takeover-";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Step {
    /// The lease is being asked for. A grant whose answer never arrives is recognised by this.
    Asked,
    /// The lease was granted, and `checkpoint_id` must be imported before the hub may publish.
    Owed,
    /// The hub database is this hold's own state.
    Done,
    /// The file could not be read: whether the database is the newest state is not known.
    Unreadable,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Takeover {
    /// The fence the relay granted, or will grant when it answers what was asked.
    pub fence: u64,
    pub step: Step,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint_id: Option<String>,
    /// `checkpoint_id` is the final state of the bot's last holder, not a lapsed one's report.
    #[serde(default)]
    pub handoff: bool,
    /// The owner had not stopped the hub here when the lease was granted. The imported database
    /// carries its last holder's stop, which is not about this machine (D14).
    #[serde(default)]
    pub runs_here: bool,
    /// Why the hub went on with this machine's own copy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub older_copy: Option<Trouble>,
}

impl Takeover {
    pub fn done(fence: u64) -> Self {
        Self {
            fence,
            step: Step::Done,
            checkpoint_id: None,
            handoff: false,
            runs_here: false,
            older_copy: None,
        }
    }

    /// Whether the hub is to run here although its database may carry another machine's stop.
    pub fn owes_running(&self) -> bool {
        self.step == Step::Owed && self.runs_here
    }

    /// The bot's newest state while this machine still owes its import, when that is known.
    pub fn newest(&self) -> Option<String> {
        (self.step == Step::Owed && self.handoff)
            .then(|| self.checkpoint_id.clone())
            .flatten()
    }
}

/// The record of `bot`; `None` when the data directory cannot be resolved.
pub fn path_for(bot: &SupervisorId) -> Option<PathBuf> {
    crate::remote::auth::canonical_remote_dir().map(|dir| dir.join(format!("{PREFIX}{bot}.json")))
}

pub async fn load(path: &Path) -> Option<Takeover> {
    let read = match tokio::fs::read(path).await {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|error| error.to_string()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(error) => Err(error.to_string()),
    };
    Some(read.unwrap_or_else(|error| {
        tracing::error!(%error, path = %path.display(), "the record of a supervisor takeover cannot be read; this machine publishes no checkpoint of the bot");
        Takeover {
            step: Step::Unreadable,
            older_copy: Some(Trouble {
                code: "SUPERVISOR_TAKEOVER_UNREADABLE".to_owned(),
                message: format!(
                    "this machine cannot tell whether its copy of the bot is the newest one \
                     ({}: {error}), so it hands no state on. If it is the newest, delete that file \
                     and restart Ferryx; otherwise unhost the bot here and host it on the machine \
                     that ran it last",
                    path.display()
                ),
            }),
            ..Takeover::done(0)
        }
    }))
}

pub async fn save(path: PathBuf, takeover: Takeover) -> Result<(), String> {
    ferryx_foundation::blocking::run_blocking(move || {
        ferryx_foundation::remote_paths::write_private_json_unlocked(&path, &takeover)
            .map_err(|error| ferryx_foundation::ipc_error::IpcError::internal(error.to_string()))
    })
    .await
    .map_err(|error| error.message)
}
