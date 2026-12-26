pub use ferryx_remote_gateway::remote::repo_discovery::*;

#[cfg(test)]
#[allow(unused_imports)]
use {
    super::{
        auth::{DeviceAccessScope, DevicePermission},
        filesystem::{self, BrowseLimits, CancelOnDrop, FsError},
        machine_protocol::{DiscoveredRepository, Repositories, DIRECTORY_JSON_MAX_BYTES},
        server::Refusal,
        state::RemoteGatewayState,
    },
    axum::{
        extract::{Extension, RawQuery, State},
        http::{header, HeaderMap, StatusCode},
        response::{IntoResponse, Response},
        Json,
    },
    std::{
        collections::{HashMap, VecDeque},
        io::Read,
        path::{Path, PathBuf},
        sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        },
        time::{Duration, Instant},
    },
};

#[cfg(test)]
#[path = "repo_discovery_tests.rs"]
mod tests;
