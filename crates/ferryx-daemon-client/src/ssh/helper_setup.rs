//! What is left of the remote helper on the desktop side, until the release after
//! `remove-ssh-remote-helper`: the [`HelperLocation`] that persisted SSH session descriptors still
//! name, and the drain that retires helpers owning no session. Remove this module in the release
//! after.

use serde::Deserialize;
use serde::Serialize;

/// Where an earlier release installed a remote helper. Persisted SSH session descriptors still
/// carry it, and their bridge reconnects to that helper until the session ends.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HelperLocation {
    pub executable: String,
    pub root: String,
}
