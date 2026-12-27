pub use ferryx_remote_gateway::remote::machine_operation_journal::*;

#[cfg(test)]
#[allow(unused_imports)]
use {
    super::machine_protocol::{Operation, OperationOutcome},
    crate::agent_control::events::{JournalBatch, ObservationHistory},
    crate::agent_control::pending_input::{PendingInput, PendingInputEntry},
    std::{
        collections::BTreeMap,
        path::{Path, PathBuf},
        time::{Duration, Instant},
    },
};

#[cfg(test)]
#[path = "journal_contention_tests.rs"]
mod contention_tests;
