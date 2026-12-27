#![allow(unused_imports, dead_code)]

#[path = "../remote_support/mod.rs"]
mod remote_support;

pub use remote_support::*;

/// Mirrors the `remote` module tree these tests were inline in, so `super::` paths and the
/// re-exec test filters resolve unchanged.
#[path = "."]
mod remote {
    pub use crate::remote_support::remote::*;

    mod machine_grid_tests;
    mod workspace_api_tests;

    #[path = "."]
    pub mod machine_events {
        pub use ferryx_daemon::remote::machine_events::*;

        use {
            parking_lot::Mutex,
            serde_json::{json, Value},
            std::sync::Arc,
            tokio::sync::broadcast,
        };

        mod machine_event_cancellation_tests;
        #[cfg(unix)]
        mod machine_event_prompt_push_tests;
        mod machine_event_snapshot_race_tests;
    }

    #[path = "."]
    pub mod machine_operation_journal {
        pub use ferryx_daemon::remote::machine_operation_journal::*;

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

        #[path = "journal_contention_tests.rs"]
        mod contention_tests;
    }

    #[path = "."]
    pub mod workspace_api {
        pub use ferryx_daemon::remote::workspace_api::*;

        use {
            super::{
                auth::{DeviceAccessScope, DevicePermission},
                backend::RemoteSessionBackend,
                machine_operation_journal::{Begin, Record},
                machine_protocol::*,
                server::Refusal,
                state::RemoteGatewayState,
            },
            axum::{
                body::Bytes,
                extract::{Path, State},
                http::{HeaderMap, StatusCode},
                response::{IntoResponse, Response},
                Json,
            },
            sha2::{Digest, Sha256},
            std::{
                path::PathBuf,
                sync::{
                    atomic::{AtomicBool, Ordering},
                    Arc,
                },
                time::{Duration, Instant},
            },
        };

        #[path = "workspace_api_probe_tests.rs"]
        mod project_probe_tests;

        #[path = "."]
        pub mod worktrees {
            pub use ferryx_daemon::remote::workspace_api::worktrees::*;

            use {
                super::*,
                crate::worktree::{
                    CreateWorktreeOptions, WorkspaceRegistry, WorktreeError, WorktreeManager,
                },
            };

            #[path = "worktree_authority_tests.rs"]
            mod authority_tests;
            #[path = "worktree_publication_tests.rs"]
            mod publication_tests;
            #[cfg(unix)]
            #[path = "worktree_wire_proof_tests.rs"]
            mod wire_proof_tests;
        }
    }

    #[path = "."]
    pub mod server {
        pub use crate::remote_support::server::*;

        mod desktop_reference_chat_tests;
        mod reference_chat_query_tests;
    }
}
