//! The scope the gateway server suites resolve through `super::*`.

pub use ferryx_remote_gateway::remote::server::*;

#[allow(unused_imports)]
use crate::remote::auth::{AuthError, DeviceAccessScope, DeviceInfo, DevicePermission};
#[allow(unused_imports)]
use crate::remote::backend::{
    RecoveryStream, RemoteRecoveryStatus, RemoteSessionBackend, RemoteSessionDetails,
};
#[allow(unused_imports)]
use crate::remote::browser_admission::AdmissionController;
#[allow(unused_imports)]
use crate::remote::browser_backend::{DesktopScope, RemoteBrowserBackend, RemoteBrowserError};
#[allow(unused_imports)]
use crate::remote::browser_protocol::ServerMessage;
#[allow(unused_imports)]
use crate::remote::browser_security::sanitize_public_string;
#[allow(unused_imports)]
use crate::remote::browser_ws::BrowserWsSession;
#[allow(unused_imports)]
use crate::remote::mirror::{GridSource, RemoteTerminalMirror, SharedGridMirror};
#[allow(unused_imports)]
use crate::remote::protocol::RemoteGridFrame;
#[allow(unused_imports)]
use crate::remote::protocol::{
    ClientControlMessage, RemoteActiveDesktopSelection, RemoteCreateWorktreeRequest,
    RemoteDeleteWorktreeRequest, RemoteEventMessage, RemoteProjectInfo,
    RemoteSelectWorkspaceRequest, RemoteSelectionRequestPayload, RemoteTerminalSession,
    RemoteTerminalTabInfo, RemoteWorkspaceState, RemoteWorktreeInfo,
};
#[allow(unused_imports)]
use crate::remote::reference_chat::control as reference_control;
#[allow(unused_imports)]
use crate::remote::reference_chat::files as reference_files;
#[allow(unused_imports)]
use crate::remote::reference_chat::history as reference_history;
#[allow(unused_imports)]
use crate::remote::reference_chat::input::{self as reference_input, ReferenceInputClock};
#[allow(unused_imports)]
use crate::remote::reference_chat::payload as reference_payload;
#[allow(unused_imports)]
use crate::remote::reference_chat::prompts as reference_prompts;
#[allow(unused_imports)]
use crate::remote::reference_chat::screen_cache as reference_screen_cache;
#[allow(unused_imports)]
use crate::remote::reference_chat::types as reference_types;
#[allow(unused_imports)]
use crate::remote::reference_chat::watch as reference_watch;
#[allow(unused_imports)]
use crate::remote::state::{
    RemoteGatewayState, RemoteNetworkMode, REMOTE_ACTIVE_SELECTION_CHANGED_EVENT,
};
#[allow(unused_imports)]
use crate::scoped_contracts::{
    AttachmentReceipt, ScopeError, ScopeErrorCode, ATTACHMENT_MAX_FILE_BYTES,
};
#[allow(unused_imports)]
use crate::terminal::{AttachmentSnapshot, OutputChunk, SessionAttachment, TerminalSignal};
#[allow(unused_imports)]
use crate::worktree::{parse_host_scoped_session_id, CreateWorktreeOptions, WorktreeIdentity};
#[allow(unused_imports)]
use axum::{
    extract::{
        rejection::QueryRejection,
        ws::{Message, WebSocket, WebSocketUpgrade},
        Path as AxumPath, Query, State,
    },
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{delete, get, post},
    Json, Router,
};
#[allow(unused_imports)]
use futures_util::future::BoxFuture;
#[allow(unused_imports)]
use futures_util::{SinkExt, StreamExt};
#[allow(unused_imports)]
use serde::{Deserialize, Serialize};
#[allow(unused_imports)]
use std::net::SocketAddr;
#[allow(unused_imports)]
use std::path::{Path, PathBuf};
#[allow(unused_imports)]
use std::sync::Arc;
#[allow(unused_imports)]
use std::time::{Duration, Instant};
#[allow(unused_imports)]
use tokio::sync::broadcast;
#[allow(unused_imports)]
use tokio::sync::mpsc;
#[allow(unused_imports)]
use tower_http::cors::{AllowOrigin, Any, CorsLayer};

#[path = "server/acknowledge_outcome_status_tests.rs"]
mod acknowledge_outcome_status_tests;
#[path = "server/attention_inventory_tests.rs"]
mod attention_inventory_tests;
#[path = "cors_allowlist_tests.rs"]
mod cors_allowlist_tests;
#[path = "events_socket_lease_tests.rs"]
mod events_socket_lease_tests;
#[path = "server/file_read_session_base_tests.rs"]
mod file_read_session_base_tests;
#[path = "server/gateway_capability_name_tests.rs"]
mod gateway_capability_name_tests;
#[path = "grant_scope_tests.rs"]
mod grant_scope_tests;
#[path = "server/install_progress_tests.rs"]
mod install_progress_tests;
#[path = "p19_insecure_direct_tests.rs"]
mod p19_insecure_direct_tests;
#[path = "p20_insecure_relay_tests.rs"]
mod p20_insecure_relay_tests;
#[path = "server/paired_browser_command_tests.rs"]
mod paired_browser_command_tests;
#[path = "preference_http_tests.rs"]
mod preference_http_tests;
#[path = "server/published_origin_tests.rs"]
mod published_origin_tests;
#[path = "server/reference_card_answer_status_tests.rs"]
mod reference_card_answer_status_tests;
#[path = "server/reference_history_watch_route_tests.rs"]
mod reference_history_watch_route_tests;
#[path = "token_lifetime_tests.rs"]
mod token_lifetime_tests;
#[path = "server/user_activity_tests.rs"]
mod user_activity_tests;
#[path = "server/vault_routes_tests.rs"]
mod vault_routes_tests;
