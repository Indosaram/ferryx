//! Pure paired-host session snapshot DTO.

use crate::supervisor::panel_contract::FleetSession;

/// A paired host the daemon's fleet watcher follows, with its sessions.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PairedHost {
    pub host_id: String,
    /// Contact with the host is lost: its sessions are the last ones heard from it.
    pub stale: bool,
    pub sessions: Vec<FleetSession>,
}
