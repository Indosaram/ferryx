#![allow(unused_imports, dead_code)]

#[path = "../remote_support/mod.rs"]
mod remote_support;

pub use remote_support::*;

/// Mirrors the `remote` module tree these tests were inline in, so `super::` paths and the
/// re-exec test filters resolve unchanged.
#[path = "."]
mod remote {
    pub use crate::remote_support::remote::*;

    mod filesystem_tests;
    mod holder_label_http_tests;
    mod layout_route_tests;
    mod session_attention_privacy_tests;
    mod workspace_view_route_tests;
    mod worktree_file_read_tests;

    #[path = "."]
    pub mod headless_browser_backend {
        pub use ferryx_daemon::remote::headless_browser_backend::*;

        #[path = "headless_browser_route_tests.rs"]
        mod route_tests;
    }

    #[path = "."]
    pub mod repo_discovery {
        pub use ferryx_daemon::remote::repo_discovery::*;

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

        #[path = "repo_discovery_tests.rs"]
        mod tests;
    }

    #[path = "."]
    pub mod resources_api {
        pub use ferryx_daemon::remote::resources_api::*;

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

        #[path = "resources_api_tests.rs"]
        mod tests;
    }

    #[path = "."]
    pub mod server {
        pub use crate::remote_support::server::*;

        mod capability_tests;
        mod same_device_reconnect_tests;
        #[path = "server_tests.rs"]
        mod tests;

        #[path = "."]
        pub mod machine_owner_socket {
            pub use ferryx_daemon::remote::server::machine_owner_socket::*;

            use {
                axum::{
                    body::to_bytes,
                    http::{header, StatusCode},
                },
                futures_util::StreamExt,
                std::time::Duration,
                tokio_tungstenite::tungstenite::{
                    client::IntoClientRequest, handshake::derive_accept_key,
                },
            };

            #[path = "machine_owner_socket_tests.rs"]
            mod tests;
        }
    }
}
