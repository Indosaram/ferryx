//! Supervisor and voice HTTP route handlers over `ferryx_remote_gateway::remote::server`.

pub use ferryx_remote_gateway::remote::server::*;

#[path = "live_voice_api.rs"]
pub mod live_voice_api;
#[path = "supervisor_api.rs"]
pub mod supervisor_api;
#[path = "supervisor_chat_api.rs"]
pub mod supervisor_chat_api;
#[path = "supervisor_chat_peer_api.rs"]
pub mod supervisor_chat_peer_api;
#[path = "supervisor_memory_peer_api.rs"]
pub mod supervisor_memory_peer_api;
#[path = "voice_api.rs"]
pub mod voice_api;

#[allow(unused_imports)]
use crate::remote::auth::{AuthError, DeviceAccessScope, DeviceInfo, DevicePermission};
#[allow(unused_imports)]
use crate::remote::backend::{
    RecoveryStream, RemoteRecoveryStatus, RemoteSessionBackend, RemoteSessionDetails,
};
#[allow(unused_imports)]
use crate::remote::protocol::{
    ClientControlMessage, RemoteActiveDesktopSelection, RemoteCreateWorktreeRequest,
    RemoteDeleteWorktreeRequest, RemoteEventMessage, RemoteGridFrame, RemoteProjectInfo,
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
use tokio::sync::{broadcast, mpsc};
