pub use ferryx_remote_gateway::remote::workspace_api::*;

pub mod worktrees;

#[cfg(test)]
#[allow(unused_imports)]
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

#[cfg(test)]
#[path = "workspace_api_probe_tests.rs"]
mod project_probe_tests;
