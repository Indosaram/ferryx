//! Re-export of [`ferryx_hub_runtime::supervisor_checkpoint`] plus the `ferryx_account`-backed
//! move/promotion integration test suite.

pub use ferryx_hub_runtime::supervisor_checkpoint::*;

#[cfg(test)]
#[allow(unused_imports)]
use {
    crate::daemon::supervisor_lease_role::LEASE_CHECKPOINT_MISMATCH,
    crate::remote::protocol::{SupervisorLeaseAck, SupervisorLeaseOutcome},
    crate::supervisor_takeover::{self as takeover, Step, Takeover},
    serde::{Deserialize, Serialize},
    sha2::{Digest, Sha256},
    std::path::{Path, PathBuf},
    std::sync::atomic::{AtomicUsize, Ordering},
    std::sync::Arc,
};

#[cfg(test)]
#[path = "supervisor_checkpoint_tests.rs"]
mod tests;
