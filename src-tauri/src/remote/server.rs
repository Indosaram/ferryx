#[path = "agent_control_service.rs"]
pub(crate) mod agent_control_service;
#[path = "machine_owner_socket.rs"]
mod machine_owner_socket;
#[cfg(feature = "hub")]
#[path = "supervisor_api.rs"]
pub(crate) mod supervisor_api;
#[cfg(feature = "hub")]
#[path = "supervisor_chat_api.rs"]
pub(crate) mod supervisor_chat_api;
#[cfg(feature = "hub")]
#[path = "supervisor_chat_peer_api.rs"]
pub(crate) mod supervisor_chat_peer_api;
#[cfg(feature = "hub")]
#[path = "supervisor_memory_peer_api.rs"]
pub(crate) mod supervisor_memory_peer_api;
#[cfg(feature = "hub")]
#[path = "voice_api.rs"]
pub(crate) mod voice_api;
use crate::remote::auth::{AuthError, DeviceAccessScope, DeviceInfo, DevicePermission};
use crate::remote::backend::{
    RecoveryStream, RemoteRecoveryStatus, RemoteSessionBackend, RemoteSessionDetails,
};
use crate::remote::browser_admission::AdmissionController;
use crate::remote::browser_backend::{DesktopScope, RemoteBrowserBackend, RemoteBrowserError};
use crate::remote::browser_protocol::ServerMessage;
use crate::remote::browser_security::sanitize_public_string;
use crate::remote::browser_ws::BrowserWsSession;
use crate::remote::mirror::{GridSource, RemoteTerminalMirror, SharedGridMirror};
use crate::remote::protocol::RemoteGridFrame;
pub use crate::remote::protocol::RemoteTerminalTabInfo as RemoteTerminalTab;
use crate::remote::protocol::{
    ClientControlMessage, RemoteActiveDesktopSelection, RemoteCreateWorktreeRequest,
    RemoteDeleteWorktreeRequest, RemoteEventMessage, RemoteProjectInfo,
    RemoteSelectWorkspaceRequest, RemoteSelectionRequestPayload, RemoteTerminalSession,
    RemoteTerminalTabInfo, RemoteWorkspaceState, RemoteWorktreeInfo,
};
use crate::remote::state::{
    RemoteGatewayState, RemoteNetworkMode, REMOTE_ACTIVE_SELECTION_CHANGED_EVENT,
};
use crate::terminal::{AttachmentSnapshot, OutputChunk, SessionAttachment, TerminalSignal};
use crate::worktree::{parse_host_scoped_session_id, CreateWorktreeOptions, WorktreeIdentity};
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
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::broadcast;
use tokio::sync::mpsc;
use tower_http::cors::{AllowOrigin, Any, CorsLayer};

mod agent_account_routes;
mod agent_history_routes;
mod browser_routes;
mod capability_routes;
mod cors_origins;
mod desktop_reference_chat;
mod device_pairing;
mod events_socket;
mod file_routes;
mod gateway_listener;
mod git_routes;
mod grid_socket;
mod input_writes;
mod machine_http;
mod machine_socket;
mod push_routes;
mod reference_chat_context;
mod reference_chat_routes;
mod router_fallbacks;
mod team_routes;
mod terminal_frames;
mod terminal_socket;
mod token_lifetime;
mod vault_routes;
mod workspace_boundaries;
mod workspace_selection;
mod workspace_state;

use agent_account_routes::*;
pub use agent_history_routes::*;
pub use browser_routes::*;
pub(super) use capability_routes::*;
pub(crate) use cors_origins::*;
pub(crate) use desktop_reference_chat::*;
pub use device_pairing::*;
use events_socket::*;
use file_routes::*;
pub use gateway_listener::*;
pub(crate) use git_routes::*;
pub(crate) use grid_socket::*;
pub(crate) use input_writes::*;
pub(crate) use machine_http::*;
pub(crate) use machine_socket::*;
use push_routes::*;
pub(crate) use reference_chat_context::*;
pub(crate) use reference_chat_routes::*;
pub(crate) use router_fallbacks::*;
pub(super) use team_routes::*;
pub(crate) use terminal_frames::*;
pub(super) use terminal_socket::*;
pub use token_lifetime::*;
use vault_routes::*;
pub(super) use workspace_boundaries::*;
pub use workspace_selection::*;
pub(crate) use workspace_state::*;

#[cfg(test)]
mod attention_inventory_tests;

/// D1.13: a direct-path switch redials an open terminal from the same device while its relayed
/// socket may still hold the lease, so the occupancy check must hand the device its own lease
/// instead of answering `CONTROL_CONFLICT`.
#[cfg(test)]
mod same_device_reconnect_tests;

#[cfg(feature = "local-split-qa")]
#[path = "machine_delivery_observer.rs"]
pub(crate) mod machine_delivery_observer;
#[cfg(all(test, unix))]
#[path = "../../tests/support/machine_input_cancellation.rs"]
pub(crate) mod machine_input_cancellation_tests;
#[cfg(test)]
#[path = "../../tests/support/machine_input_fixture.rs"]
pub(crate) mod machine_input_fixture;
#[cfg(test)]
#[path = "machine_input_probe.rs"]
pub(crate) mod machine_input_probe;
#[cfg(test)]
pub(crate) mod machine_teardown_probe;

#[path = "machine_output_writer.rs"]
mod machine_output_writer;
use machine_output_writer::{machine_control, machine_frame, machine_send};

#[cfg(test)]
mod published_origin_tests;

#[cfg(test)]
mod gateway_capability_name_tests;

#[cfg(test)]
mod file_read_session_base_tests;

#[cfg(test)]
mod paired_browser_command_tests;

#[cfg(test)]
mod install_progress_tests;

use crate::remote::reference_chat::control as reference_control;
use crate::remote::reference_chat::files as reference_files;
use crate::remote::reference_chat::history as reference_history;
use crate::remote::reference_chat::input::{self as reference_input, ReferenceInputClock};
use crate::remote::reference_chat::payload as reference_payload;
use crate::remote::reference_chat::prompts as reference_prompts;
use crate::remote::reference_chat::screen_cache as reference_screen_cache;
use crate::remote::reference_chat::types as reference_types;
use crate::remote::reference_chat::watch as reference_watch;
use crate::scoped_contracts::{
    AttachmentReceipt, ScopeError, ScopeErrorCode, ATTACHMENT_MAX_FILE_BYTES,
};
use futures_util::future::BoxFuture;

#[cfg(test)]
mod reference_history_watch_route_tests;

#[cfg(test)]
mod acknowledge_outcome_status_tests;

#[cfg(test)]
#[path = "desktop_reference_chat_tests.rs"]
mod desktop_reference_chat_tests;

pub fn create_remote_router(state: Arc<RemoteGatewayState>) -> Router {
    let cors_state = Arc::clone(&state);
    let cors = CorsLayer::new()
        .allow_origin(AllowOrigin::predicate(move |origin, parts| {
            cors_origin_allowed(&cors_state, origin, parts)
        }))
        .allow_methods(Any)
        .allow_headers(Any)
        .expose_headers([axum::http::HeaderName::from_static(ROTATED_TOKEN_HEADER)]);

    #[cfg_attr(not(any(feature = "hub", feature = "mail")), allow(unused_mut))]
    let mut router = Router::new()
        .route(
            super::api_catalog::LLMS_TXT_PATH,
            get(super::api_catalog::llms_txt),
        )
        .route(
            super::api_catalog::API_HELP_PATH,
            get(super::api_catalog::api_help),
        )
        .route("/api/v1/health", get(health_check))
        .route("/api/v1/capabilities", get(get_capabilities))
        .route(
            "/api/v1/direct/offer",
            post(super::direct_api::direct_offer_handler).layer(
                axum::extract::DefaultBodyLimit::max(
                    crate::paired_host::direct_wire::MAX_DIRECT_BODY_BYTES,
                ),
            ),
        )
        .route(
            "/api/v1/direct/webrtc/offer",
            post(super::webrtc_direct::webrtc_offer_handler).layer(
                axum::extract::DefaultBodyLimit::max(super::webrtc_direct::MAX_WEBRTC_OFFER_BYTES),
            ),
        )
        .route(
            "/api/v1/fs/directories",
            get(super::filesystem::directories),
        )
        .route(
            "/api/v1/fs/repositories",
            get(super::repo_discovery::repositories),
        )
        .route("/api/v1/resources", get(super::resources_api::read))
        .route(
            "/api/v1/resources/processes",
            get(super::resources_api::read_processes),
        )
        .route(
            "/api/v1/resources/processes/kill",
            post(super::resources_api::kill_process).layer(axum::extract::DefaultBodyLimit::max(
                super::machine_protocol::MACHINE_JSON_MAX_BYTES,
            )),
        )
        .route("/api/v1/themes", get(super::theme_api::list_themes))
        .route(
            "/api/v1/themes/{themeId}/background",
            get(super::theme_api::get_theme_background),
        )
        .route("/api/v1/pair/exchange", post(pair_exchange))
        .route(
            "/api/v1/sessions",
            get(list_sessions).post(super::session_api::create).layer(
                axum::extract::DefaultBodyLimit::max(
                    super::machine_protocol::MACHINE_JSON_MAX_BYTES,
                ),
            ),
        )
        .route(
            "/api/v1/sessions/{sessionId}",
            get(super::session_api::detail)
                .delete(super::session_api::close)
                .layer(axum::extract::DefaultBodyLimit::max(
                    super::machine_protocol::MACHINE_JSON_MAX_BYTES,
                )),
        )
        .route("/api/v1/workspace/state", get(get_workspace_state))
        .route("/api/v1/agent-history/{sessionId}", get(get_agent_history))
        // Reference chat. The same authenticated gateway, listener, and bearer policy as the
        // routes above. Composer control is POST .../control (T09). Nothing here resizes a pane
        // or signals a process.
        .route(
            "/api/v1/reference-chat/{sessionId}/history",
            get(reference_chat_history),
        )
        .route(
            "/api/v1/reference-chat/{sessionId}/payload",
            get(reference_chat_payload),
        )
        .route(
            "/api/v1/reference-chat/{sessionId}/image",
            get(reference_chat_image),
        )
        .route(
            "/api/v1/reference-chat/{sessionId}/workspace-files",
            get(reference_chat_workspace_files),
        )
        .route(
            "/api/v1/reference-chat/{sessionId}/screen",
            get(reference_chat_screen),
        )
        .route(
            "/api/v1/reference-chat/{sessionId}/acknowledge-outcome",
            post(reference_chat_acknowledge_outcome),
        )
        .route(
            "/api/v1/reference-chat/{sessionId}/prompt",
            get(reference_chat_prompt),
        )
        .route(
            "/api/v1/reference-chat/{sessionId}/prompt/resolve",
            post(reference_chat_resolve_prompt),
        )
        .route(
            "/api/v1/reference-chat/{sessionId}/submit",
            post(reference_chat_submit),
        )
        .route(
            "/api/v1/reference-chat/{sessionId}/stop",
            post(reference_chat_stop),
        )
        .route(
            "/api/v1/reference-chat/{sessionId}/answer",
            post(reference_chat_answer),
        )
        .route(
            "/api/v1/reference-chat/{sessionId}/control",
            post(reference_chat_control),
        )
        .route(
            "/api/v1/reference-chat/{sessionId}/files",
            post(reference_chat_stage_file).get(reference_chat_list_files),
        )
        .route(
            "/api/v1/reference-chat/{sessionId}/files/{fileId}",
            get(reference_chat_preview_file).delete(reference_chat_delete_file),
        )
        .route(
            "/api/v1/agent-control/sessions",
            get(agent_control_service::http_sessions),
        )
        .route(
            "/api/v1/agent-control/events",
            get(agent_control_service::http_events),
        )
        .route(
            "/api/v1/agent-control/sessions/{sessionId}",
            get(agent_control_service::http_session),
        )
        .route(
            "/api/v1/agent-control/sessions/{sessionId}/wait",
            get(agent_control_service::http_wait),
        )
        .route(
            "/api/v1/agent-control/sessions/{sessionId}/ack",
            post(agent_control_service::http_ack),
        )
        .route(
            "/api/v1/agent-control/sessions/{sessionId}/send",
            post(agent_control_service::http_send).layer(axum::extract::DefaultBodyLimit::max(
                crate::agent_control::policy::AGENT_CONTROL_HTTP_BODY_MAX,
            )),
        )
        .route(
            "/api/v1/agent-control/sessions/{sessionId}/answer",
            post(agent_control_service::http_answer).layer(axum::extract::DefaultBodyLimit::max(
                crate::agent_control::policy::AGENT_CONTROL_HTTP_BODY_MAX,
            )),
        )
        .route(
            "/api/v1/agent-control/sessions/{sessionId}/stop",
            post(agent_control_service::http_stop).layer(axum::extract::DefaultBodyLimit::max(
                crate::agent_control::policy::AGENT_CONTROL_HTTP_BODY_MAX,
            )),
        )
        .route(
            "/api/v1/agent-control/spawn",
            post(agent_control_service::http_spawn).layer(axum::extract::DefaultBodyLimit::max(
                crate::agent_control::policy::AGENT_CONTROL_HTTP_BODY_MAX,
            )),
        )
        .route(
            "/api/v1/supervisor/fence",
            post(agent_control_service::http_supervisor_fence).layer(
                axum::extract::DefaultBodyLimit::max(
                    crate::agent_control::policy::AGENT_CONTROL_HTTP_BODY_MAX,
                ),
            ),
        )
        // T9 direct controls. The stop shares the `{sessionId}` parameter name with
        // `/api/v1/sessions/{sessionId}` (the router refuses two names at one position); the
        // handler reads the segment as a `<hostId>:<backendSessionId>` handle. Neither route goes
        // through the hub or the engine.
        .route(
            "/api/v1/sessions/{sessionId}/stop",
            post(agent_control_service::http_session_ref_stop).layer(
                axum::extract::DefaultBodyLimit::max(
                    crate::agent_control::policy::AGENT_CONTROL_HTTP_BODY_MAX,
                ),
            ),
        )
        .route(
            "/api/v1/supervisor/decisions/{sessionRef}/answer",
            post(agent_control_service::http_decision_answer).layer(
                axum::extract::DefaultBodyLimit::max(
                    crate::agent_control::policy::AGENT_CONTROL_HTTP_BODY_MAX,
                ),
            ),
        )
        .route(
            "/api/v1/workspace/projects",
            get(super::workspace_api::list_scoped)
                .post(register_project_boundary)
                .layer(axum::extract::DefaultBodyLimit::max(
                    super::machine_protocol::MACHINE_JSON_MAX_BYTES,
                )),
        )
        .route(
            "/api/v1/workspace/projects/{workspaceId}",
            axum::routing::delete(unregister_project_boundary).layer(
                axum::extract::DefaultBodyLimit::max(
                    super::machine_protocol::MACHINE_JSON_MAX_BYTES,
                ),
            ),
        );
    #[cfg(feature = "mail")]
    {
        router = router
            .route(
                "/api/v1/mail/call",
                post(super::mail_api::http_call).layer(axum::extract::DefaultBodyLimit::max(
                    super::mail_api::MAIL_CALL_BODY_MAX,
                )),
            )
            .route("/api/v1/mail/status", get(super::mail_api::http_status))
            .route("/api/v1/mail/events", get(super::mail_api::ws_events))
            .route(
                "/api/v1/mail/attachments/download",
                get(super::mail_api::http_download_attachment),
            );
    }
    #[cfg(feature = "hub")]
    {
        router = router
            .route("/api/v1/voice/status", get(voice_api::http_status))
            .route(
                "/api/v1/voice/transcribe",
                post(voice_api::http_transcribe).layer(axum::extract::DefaultBodyLimit::max(
                    voice_api::VOICE_TRANSCRIBE_BODY_MAX,
                )),
            )
            .route(
                "/api/v1/voice/speak",
                post(voice_api::http_speak).layer(axum::extract::DefaultBodyLimit::max(
                    voice_api::VOICE_TRANSCRIBE_BODY_MAX,
                )),
            )
            .route("/api/v1/supervisor", get(supervisor_api::http_snapshot))
            .route("/api/v1/supervisor/panel", get(supervisor_api::http_panel))
            .route("/api/v1/supervisor/prs", get(supervisor_api::http_prs))
            .route(
                "/api/v1/fleet/sessions",
                get(supervisor_api::http_fleet_sessions),
            )
            .route("/api/v1/supervisor/start", post(supervisor_api::http_start))
            .route(
                "/api/v1/supervisor/bots",
                get(supervisor_api::bots::http_list)
                    .post(supervisor_api::bots::http_create)
                    .layer(axum::extract::DefaultBodyLimit::max(
                        crate::agent_control::policy::AGENT_CONTROL_HTTP_BODY_MAX,
                    )),
            )
            .route(
                "/api/v1/supervisor/bots/unhost",
                post(supervisor_api::bots::http_unhost),
            )
            .route(
                "/api/v1/supervisor/bots/{id}/{verb}",
                post(supervisor_api::bots::http_change).layer(
                    axum::extract::DefaultBodyLimit::max(
                        crate::agent_control::policy::AGENT_CONTROL_HTTP_BODY_MAX,
                    ),
                ),
            )
            .route(
                "/api/v1/supervisor/release-to",
                post(supervisor_api::http_release_to).layer(axum::extract::DefaultBodyLimit::max(
                    crate::agent_control::policy::AGENT_CONTROL_HTTP_BODY_MAX,
                )),
            )
            .route(
                "/api/v1/supervisor/checkpoint",
                get(supervisor_api::http_checkpoint),
            )
            .route(
                "/api/v1/supervisor/adopt-archived",
                post(supervisor_api::http_adopt_archived).layer(
                    axum::extract::DefaultBodyLimit::max(
                        crate::agent_control::policy::AGENT_CONTROL_HTTP_BODY_MAX,
                    ),
                ),
            )
            .route(
                "/api/v1/supervisor/setup",
                get(supervisor_api::http_setup_status)
                    .post(supervisor_api::http_setup_run)
                    .layer(axum::extract::DefaultBodyLimit::max(64 * 1024)),
            )
            .route(
                "/api/v1/supervisor/adopt-all",
                post(supervisor_api::http_adopt_all),
            )
            .route(
                "/api/v1/supervisor/request",
                post(supervisor_api::http_request).layer(axum::extract::DefaultBodyLimit::max(
                    crate::agent_control::policy::AGENT_CONTROL_HTTP_BODY_MAX,
                )),
            )
            .route(
                "/api/v1/supervisor/conversation",
                get(supervisor_api::http_conversation),
            )
            .route(
                "/api/v1/supervisor/converse",
                post(supervisor_api::http_converse).layer(axum::extract::DefaultBodyLimit::max(
                    crate::agent_control::policy::AGENT_CONTROL_HTTP_BODY_MAX,
                )),
            )
            .route(
                "/api/v1/supervisor/transcript",
                get(supervisor_api::http_transcript),
            )
            .route(
                "/api/v1/supervisor/memory",
                get(supervisor_api::http_memory)
                    .post(supervisor_api::http_memory_post)
                    .layer(axum::extract::DefaultBodyLimit::max(
                        crate::agent_control::policy::AGENT_CONTROL_HTTP_BODY_MAX,
                    )),
            )
            .route(
                "/api/v1/supervisor/pause",
                post(supervisor_api::http_pause).layer(axum::extract::DefaultBodyLimit::max(
                    crate::agent_control::policy::AGENT_CONTROL_HTTP_BODY_MAX,
                )),
            )
            .route(
                "/api/v1/supervisor/actions/{id}/undo",
                post(supervisor_api::http_action_undo),
            )
            .route(
                "/api/v1/supervisor/observe",
                post(supervisor_api::http_observe).layer(axum::extract::DefaultBodyLimit::max(
                    crate::agent_control::policy::AGENT_CONTROL_HTTP_BODY_MAX,
                )),
            )
            .route(
                "/api/v1/supervisor/lane-lifecycle",
                post(supervisor_api::http_lane_lifecycle).layer(
                    axum::extract::DefaultBodyLimit::max(
                        crate::agent_control::policy::AGENT_CONTROL_HTTP_BODY_MAX,
                    ),
                ),
            )
            // A standby desktop of the same account. End-to-end transport is enforced by the
            // standby's client (`e2e_only`) and by the relay, which refuses every plaintext
            // `/host/*` request (`E2E_REQUIRED`); this gateway does not check the transport.
            .route(
                "/api/v1/supervisor/peer/read",
                post(supervisor_api::peer::http_peer_read).layer(
                    axum::extract::DefaultBodyLimit::max(
                        crate::agent_control::policy::AGENT_CONTROL_HTTP_BODY_MAX,
                    ),
                ),
            )
            .route(
                "/api/v1/supervisor/peer/converse",
                post(supervisor_api::peer::http_peer_converse).layer(
                    axum::extract::DefaultBodyLimit::max(
                        crate::agent_control::policy::AGENT_CONTROL_HTTP_BODY_MAX,
                    ),
                ),
            )
            .route(
                "/api/v1/supervisor/peer/control",
                post(supervisor_api::peer::http_peer_control).layer(
                    axum::extract::DefaultBodyLimit::max(
                        crate::agent_control::policy::AGENT_CONTROL_HTTP_BODY_MAX,
                    ),
                ),
            )
            // Supervisor chat (plan goat-supervisor-lease-chat-ui). The two peer routes are another
            // machine's (the relay carries them only end to end); the device routes below them are
            // the phone's and CarPlay's.
            .route(
                "/api/v1/supervisor/peer/chat",
                post(supervisor_chat_peer_api::http_peer_chat).layer(
                    axum::extract::DefaultBodyLimit::max(
                        ferryx_hub_proto::supervisor_chat::SEND_TURN_BODY_MAX,
                    ),
                ),
            )
            .route(
                "/api/v1/supervisor/peer/memory-sync",
                post(supervisor_memory_peer_api::http_peer_memory_sync).layer(
                    axum::extract::DefaultBodyLimit::max(ferryx_hub_proto::sync::EXCHANGE_BODY_MAX),
                ),
            )
            .route(
                "/api/v1/supervisor/chat/threads",
                get(supervisor_chat_api::http_list_threads)
                    .post(supervisor_chat_api::http_create_thread),
            )
            .route(
                "/api/v1/supervisor/chat/threads/{id}",
                get(supervisor_chat_api::http_thread_detail),
            )
            .route(
                "/api/v1/supervisor/chat/threads/{id}/children",
                post(supervisor_chat_api::http_create_child_thread),
            )
            .route(
                "/api/v1/supervisor/chat/threads/{id}/events",
                get(supervisor_chat_api::http_thread_events),
            )
            .route(
                "/api/v1/supervisor/chat/threads/{id}/stream",
                get(supervisor_chat_api::http_resume_stream),
            )
            .route(
                "/api/v1/supervisor/chat/threads/{id}/turns",
                post(supervisor_chat_api::http_send_turn).layer(
                    axum::extract::DefaultBodyLimit::max(
                        ferryx_hub_proto::supervisor_chat::SEND_TURN_BODY_MAX,
                    ),
                ),
            )
            .route(
                "/api/v1/supervisor/chat/threads/{id}/turns/{requestId}/cancel",
                post(supervisor_chat_api::http_cancel_turn),
            )
            .route(
                "/api/v1/supervisor/chat/outbox",
                get(supervisor_chat_api::http_outbox_list),
            )
            .route(
                "/api/v1/supervisor/chat/outbox/{requestId}",
                delete(supervisor_chat_api::http_outbox_discard),
            )
            .route(
                "/api/v1/supervisor/harnesses",
                get(supervisor_chat_api::http_list_harnesses),
            )
            .route(
                "/api/v1/supervisor/harnesses/discover",
                get(supervisor_chat_api::http_discover_harnesses),
            )
            .route(
                "/api/v1/supervisor/mcp-servers",
                get(supervisor_chat_api::http_list_mcp_servers),
            )
            .route(
                "/api/v1/supervisor/runtime-stamps",
                get(supervisor_chat_api::http_runtime_stamps),
            )
            .route(
                "/api/v1/supervisor/memories",
                get(supervisor_chat_api::http_query_memories)
                    .post(supervisor_chat_api::http_put_memory),
            )
            .route(
                "/api/v1/supervisor/memories/{id}",
                delete(supervisor_chat_api::http_forget_memory),
            );
    }
    let mut router = router
        .route(
            "/api/v1/workspace/sidebar",
            get(super::workspace_api::sidebar),
        )
        // The layout long-poll parks up to 25 s in the daemon, so these handlers answer from
        // the in-process store instead of a daemon round trip.
        .route(
            "/api/v1/workspace/layout",
            get(layout_get_boundary).put(layout_put_boundary).layer(
                axum::extract::DefaultBodyLimit::max(
                    super::machine_protocol::MACHINE_JSON_MAX_BYTES,
                ),
            ),
        )
        .route(
            "/api/v1/workspace/operations/{requestId}",
            get(operation_boundary),
        )
        // `vaultSyncV1`: enrollment and sync for a paired device. Every route is Control-gated
        // and refuses while the broker does not hold the writer lock, so a caller retries
        // instead of acting unowned.
        .route(
            "/api/v1/vault/join",
            post(super::vault_sync_api::join).layer(axum::extract::DefaultBodyLimit::max(
                super::vault_sync_api::VAULT_JOIN_JSON_MAX_BYTES,
            )),
        )
        .route(
            "/api/v1/vault/join/approve",
            post(super::vault_sync_api::join_approve).layer(axum::extract::DefaultBodyLimit::max(
                super::vault_sync_api::VAULT_JOIN_JSON_MAX_BYTES,
            )),
        )
        .route(
            "/api/v1/vault/join/auto",
            post(super::vault_sync_api::join_auto).layer(axum::extract::DefaultBodyLimit::max(
                super::vault_sync_api::VAULT_JOIN_JSON_MAX_BYTES,
            )),
        )
        .route(
            "/api/v1/vault/devices/introduction",
            get(super::vault_sync_api::devices_introduction),
        )
        .route(
            "/api/v1/vault/devices/introduce",
            post(super::vault_sync_api::devices_introduce).layer(
                axum::extract::DefaultBodyLimit::max(
                    super::vault_sync_api::VAULT_INTRO_JSON_MAX_BYTES,
                ),
            ),
        )
        .route(
            "/api/v1/vault/join/reject",
            post(super::vault_sync_api::join_reject),
        )
        .route(
            "/api/v1/vault/sync/apply",
            post(super::vault_sync_api::sync_apply).layer(axum::extract::DefaultBodyLimit::max(
                crate::vault::device_sync::MAX_SYNC_BATCH_BYTES,
            )),
        )
        .route(
            "/api/v1/vault/sync/snapshot",
            get(super::vault_sync_api::sync_snapshot),
        )
        .route(
            "/api/v1/vault/device/remove",
            post(super::vault_sync_api::device_remove).layer(axum::extract::DefaultBodyLimit::max(
                super::vault_sync_api::VAULT_JOIN_JSON_MAX_BYTES,
            )),
        )
        .route(
            "/api/v1/vault/policy",
            get(super::vault_sync_api::policy_get)
                .post(super::vault_sync_api::policy_apply)
                .layer(axum::extract::DefaultBodyLimit::max(
                    crate::vault::policy_sync::MAX_SEALED_POLICY_JSON_BYTES,
                )),
        )
        .route(
            "/api/v1/vault/lease",
            post(vault_remote_lease_request).layer(axum::extract::DefaultBodyLimit::max(
                super::machine_protocol::MACHINE_JSON_MAX_BYTES,
            )),
        )
        .route(
            "/api/v1/vault/revocations",
            get(vault_remote_revocations_stream),
        )
        .route(
            "/api/v1/vault/revocations/page",
            get(vault_remote_revocations_page),
        )
        .route(
            "/api/v1/vault/approvals/pending",
            get(vault_remote_approvals_pending),
        )
        .route(
            "/api/v1/vault/approvals/{approval_id}/decide",
            post(vault_remote_approval_decide).layer(axum::extract::DefaultBodyLimit::max(
                crate::vault::remote_approval::REMOTE_APPROVAL_BODY_MAX_BYTES,
            )),
        )
        .route(
            "/api/v1/workspace/paste-upload",
            post(paste_upload_boundary).layer(axum::extract::DefaultBodyLimit::max(
                super::machine_protocol::MACHINE_JSON_MAX_BYTES,
            )),
        )
        .route(
            "/api/v1/workspace/file-read",
            post(file_read_boundary).layer(axum::extract::DefaultBodyLimit::max(
                super::machine_protocol::MACHINE_JSON_MAX_BYTES,
            )),
        )
        .route(
            "/api/v1/workspace/worktree-file-read",
            post(worktree_file_read_boundary),
        )
        .route(
            "/api/v1/workspace/file-write",
            post(file_write_boundary).layer(axum::extract::DefaultBodyLimit::max(
                super::machine_protocol::MACHINE_JSON_MAX_BYTES,
            )),
        )
        .route(
            "/api/v1/workspace/file-list",
            post(file_list_boundary).layer(axum::extract::DefaultBodyLimit::max(
                super::machine_protocol::MACHINE_JSON_MAX_BYTES,
            )),
        )
        .route(
            "/api/v1/workspace/file-mkdir",
            post(file_mkdir_boundary).layer(axum::extract::DefaultBodyLimit::max(
                super::machine_protocol::MACHINE_JSON_MAX_BYTES,
            )),
        )
        .route("/api/v1/workspace/select", post(select_workspace))
        .route("/api/v1/workspace/selection", post(select_workspace))
        .route(
            "/api/v1/terminal/preferences",
            get(get_terminal_preferences),
        )
        .route(
            "/api/v1/workspace/worktrees",
            get(worktree_list_boundary)
                .post(worktree_mutation_boundary)
                .delete(worktree_mutation_boundary)
                .layer(axum::extract::DefaultBodyLimit::max(
                    super::machine_protocol::MACHINE_JSON_MAX_BYTES,
                )),
        )
        .route(
            "/api/v1/workspace/worktrees/status",
            get(worktree_status_boundary),
        )
        .route("/api/v1/devices", get(list_devices))
        .route("/api/v1/devices/{id}/revoke", post(revoke_device))
        .route(
            "/api/v1/devices/{id}/permission",
            post(set_device_permission),
        )
        .route("/api/v1/socket-ticket", post(issue_socket_ticket))
        .route("/api/v1/events", get(ws_events_handler))
        .route("/api/v1/terminal/{sessionId}", get(ws_terminal_handler))
        .route(
            "/api/v1/browser/sessions",
            get(list_browser_sessions).post(open_headless_browser_session),
        )
        .route(
            "/api/v1/browser/sessions/{browserId}",
            delete(close_headless_browser_session),
        )
        .route(
            "/api/v1/browser/profiles",
            get(list_headless_browser_profiles),
        )
        .route(
            "/api/v1/browser/engine",
            get(headless_browser_engine_status),
        )
        .route(
            "/api/v1/browser/engine/install",
            post(install_headless_browser_engine),
        )
        .route("/api/v1/browser/command", post(browser_command))
        .route("/api/v1/browser/identify", get(identify_browser_session))
        .route(
            "/api/v1/browser/login-handoff",
            post(browser_login_handoff).layer(axum::extract::DefaultBodyLimit::max(
                crate::browser::login_handoff::LOGIN_HANDOFF_MAX_BODY_BYTES,
            )),
        )
        .route(
            "/api/v1/browser/agent",
            get(super::browser_agent_ws::ws_browser_agent_handler),
        )
        .route("/api/v1/browser/{browserId}", get(ws_browser_handler))
        .route("/api/v1/workspace/dag", get(super::dag_api::ws_dag_handler))
        .route(
            "/api/v1/cloud/socket",
            get(super::cloud_socket::ws_socket_forward_handler),
        )
        .route("/api/v1/exec/stream", get(super::exec_api::ws_exec_handler))
        .route(
            "/api/v1/tunnel/tcp",
            get(super::tcp_forward::ws_tcp_forward_handler),
        )
        .route("/api/v1/tunnel/ssh", get(super::ssh_server::ws_ssh_handler))
        // Team-machine routes. The relay has no plaintext proxy, so they are reachable only
        // inside a paired E2E channel or on this host's own listeners.
        .route(
            "/api/v1/agent-control/team/{opName}",
            post(agent_control_service::http_team)
                .layer(axum::extract::DefaultBodyLimit::max(64 * 1024)),
        )
        .route(
            "/api/v1/agent-control/inbox",
            post(inbox_ask_route).layer(axum::extract::DefaultBodyLimit::max(64 * 1024)),
        )
        .route(
            "/api/v1/agent-control/inbox/secret",
            post(inbox_secret_route).layer(axum::extract::DefaultBodyLimit::max(64 * 1024)),
        )
        .route(
            "/api/v1/agent-control/inbox/{askId}/answer",
            post(inbox_answer_route).layer(axum::extract::DefaultBodyLimit::max(64 * 1024)),
        )
        .route(
            "/api/v1/agent-control/inbox/{askId}/cancel",
            post(inbox_cancel_route).layer(axum::extract::DefaultBodyLimit::max(64 * 1024)),
        )
        .route(
            "/api/v1/agent-control/sessions/{sessionId}/triage",
            post(session_triage_route).layer(axum::extract::DefaultBodyLimit::max(64 * 1024)),
        )
        .route(
            "/api/v1/agent-control/sessions/{sessionId}/scheduled-send",
            post(session_scheduled_send_route)
                .layer(axum::extract::DefaultBodyLimit::max(64 * 1024)),
        )
        .route(
            super::device_logs::DEVICE_LOGS_PATH,
            post(device_logs_route),
        )
        .route(
            "/api/v1/agent-history/search",
            get(agent_history_search_route),
        )
        .route(
            "/api/v1/worktrees/commit",
            post(worktree_commit_route).layer(axum::extract::DefaultBodyLimit::max(64 * 1024)),
        )
        .route(
            "/api/v1/worktrees/push",
            post(worktree_push_route).layer(axum::extract::DefaultBodyLimit::max(64 * 1024)),
        )
        .route(
            "/api/v1/worktrees/land",
            post(worktree_land_route).layer(axum::extract::DefaultBodyLimit::max(64 * 1024)),
        )
        .route(
            "/api/v1/github/pr/create",
            post(github_pr_create_route).layer(axum::extract::DefaultBodyLimit::max(64 * 1024)),
        )
        .route(
            "/api/v1/github/pr/merge",
            post(github_pr_merge_route).layer(axum::extract::DefaultBodyLimit::max(64 * 1024)),
        )
        .route(
            "/api/v1/approvals/issue",
            post(approval_issue_route).layer(axum::extract::DefaultBodyLimit::max(4 * 1024)),
        )
        .route("/api/v1/agent-accounts", get(agent_accounts_list_route))
        .route(
            "/api/v1/agent-accounts/toggle",
            post(agent_account_toggle_route).layer(axum::extract::DefaultBodyLimit::max(4 * 1024)),
        )
        .route("/api/v1/push/test", post(push_test))
        .route("/api/v1/push/session-mute", post(push_session_mute))
        .route("/api/v1/push/panel-presence", post(push_panel_presence))
        .route("/api/v1/push/apns", post(push_apns_subscribe))
        .route("/api/v1/push/apns/unsubscribe", post(push_apns_unsubscribe))
        .route("/api/v1/push/seal-key", post(push_seal_key))
        .route("/api/v1/push/preferences", post(push_preferences))
        .route("/api/push/apns", post(push_apns_subscribe))
        .route("/api/push/apns/unsubscribe", post(push_apns_unsubscribe))
        .route("/api/push/preferences", post(push_preferences))
        .fallback(remote_fallback)
        .method_not_allowed_fallback(remote_method_not_allowed)
        .layer(axum::middleware::from_fn(bot_admission_middleware))
        .layer(axum::middleware::from_fn_with_state(
            Arc::clone(&state),
            token_lifetime_middleware,
        ))
        .layer(cors)
        .layer(axum::Extension(Arc::new(
            super::filesystem::BrowseLimits::default(),
        )))
        .with_state(Arc::clone(&state));

    // Remote desktop pairing and stream routes; they run the same bearer check and then require
    // a Machine grant with Control.
    #[cfg(feature = "remote-desktop")]
    {
        router = router.merge(super::remote_desktop::router(Arc::clone(&state)));
    }

    if cfg!(not(test)) {
        // The gateway this router belongs to: the port its loopback listener actually bound
        // (`resolved_gateway_port`), so a loopback-only grant server or QA daemon on a non-default
        // port never forwards attaches to 43821 on the same host.
        let deps = attach_router_deps(&state);
        router = router.merge(crate::remote::attach_router::attach_router(deps));
    }

    // Outermost pre-CORS DNS-rebinding guard: applied AFTER every `.merge(...)`
    // (`remote_desktop`, `attach_router`) so every HTTP and WebSocket
    // route rejects spoofed/malformed `Host` headers with 403 before CORS or auth runs.
    router.layer(axum::middleware::from_fn_with_state(
        Arc::clone(&state),
        super::host_guard::host_guard_layer,
    ))
}

/// The port the gateway listener is actually bound to, falling back to `state.config.read().port`
/// before a listener is bound (for example in router-only unit tests).
///
/// Loopback-only grant listeners (`start_loopback_only_remote_server`) and ephemeral binds
/// (`config.port == 0`) listen on a port that differs from `state.config.read().port` without
/// mutating the saved config; `state.bound_address` carries the true listening port.
pub(crate) fn resolved_gateway_port(state: &RemoteGatewayState) -> u16 {
    state
        .bound_address
        .read()
        .as_deref()
        .and_then(|address| address.parse::<SocketAddr>().ok())
        .map(|address| address.port())
        .filter(|&port| port != 0)
        .unwrap_or_else(|| state.config.read().port)
}

fn attach_router_deps(
    state: &Arc<RemoteGatewayState>,
) -> Arc<crate::remote::attach_router::AttachRouterDeps> {
    let auth = Arc::clone(&state.auth_manager);
    let gateway_port = resolved_gateway_port(state);
    Arc::new(crate::remote::attach_router::AttachRouterDeps {
        gateway_addr: format!("127.0.0.1:{gateway_port}"),
        authorize: Arc::new(move |key| auth.authorizes_attach_key_bytes(key)),
        attach_peers: Arc::clone(&state.attach_peers),
        require_direct_tailscale: state.config.read().mode == RemoteNetworkMode::Tailscale,
    })
}

#[cfg(test)]
mod user_activity_tests;

#[cfg(test)]
mod reference_card_answer_status_tests;

#[cfg(test)]
#[path = "p19_insecure_direct_tests.rs"]
mod p19_insecure_direct_tests;

#[cfg(test)]
#[path = "p20_insecure_relay_tests.rs"]
mod p20_insecure_relay_tests;

#[cfg(test)]
#[path = "events_socket_lease_tests.rs"]
mod events_socket_lease_tests;

#[cfg(test)]
#[path = "token_lifetime_tests.rs"]
mod token_lifetime_tests;

#[cfg(test)]
#[path = "preference_http_tests.rs"]
mod preference_http_tests;

#[cfg(test)]
#[path = "cors_allowlist_tests.rs"]
mod cors_allowlist_tests;

// The capability document's reference-chat host identity is a cross-task contract (task 12
// consumes `referenceHostId` for its mutation target), so its regression source lives beside
// this module rather than inside it.
#[cfg(test)]
#[path = "capability_tests.rs"]
mod capability_tests;

// A malformed read query must answer the frozen machine envelope on the read routes this module
// serves, so its regression source lives beside this module too.
#[cfg(test)]
#[path = "reference_chat_query_tests.rs"]
mod reference_chat_query_tests;

#[cfg(test)]
mod tests;
