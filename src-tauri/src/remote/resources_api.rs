pub use ferryx_remote_gateway::remote::resources_api::*;

#[cfg(test)]
#[allow(unused_imports)]
use {
    crate::daemon::resource_usage::{
        HostResourceSnapshot, KillProcessError, ResourceSampler, SessionProbe,
    },
    crate::remote::state::RemoteGatewayState,
    axum::{
        extract::{Query, State},
        http::{header, HeaderMap, StatusCode},
        response::{IntoResponse, Response},
        Json,
    },
    std::path::Path,
    std::sync::{Arc, LazyLock},
};

#[cfg(test)]
#[path = "resources_api_tests.rs"]
mod tests;
