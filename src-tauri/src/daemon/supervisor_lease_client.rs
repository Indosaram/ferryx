//! Re-export of [`ferryx_hub_runtime::daemon::supervisor_lease_client`] plus the
//! `ferryx_account`-backed lease client integration test suite.

pub use ferryx_hub_runtime::daemon::supervisor_lease_client::*;

#[cfg(test)]
#[allow(unused_imports)]
use {
    crate::daemon::handover_transaction::SupervisorLeaseTransfer,
    crate::daemon::supervisor_lease_role::{
        Action, Event, LastRole, LeaseAck, Now, PersistedLease, Reservation, Role, RoleConfig,
        RoleMachine, StandDownReason,
    },
    crate::remote::protocol::{
        SupervisorLeaseAck, SupervisorLeaseAcquire, SupervisorLeaseOutcome, SupervisorLeaseQuery,
        SupervisorLeaseRelease, SupervisorLeaseRenew, SupervisorLeaseRequest,
    },
    crate::remote::relay_client::{LeaseCallError, RelayClient},
    ferryx_hub::supervisor_home::SupervisorId,
    std::collections::VecDeque,
    std::path::{Path, PathBuf},
    std::sync::atomic::{AtomicBool, Ordering},
    std::sync::Arc,
    std::time::{Duration, SystemTime, UNIX_EPOCH},
    tokio::sync::{mpsc, oneshot, watch},
};

#[cfg(test)]
#[path = "supervisor_lease_client_tests.rs"]
mod tests;
