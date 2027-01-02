//! Bridges `ferryx-remote-gateway`'s hub-free [`SupervisorGatewayBridge`] seam into
//! `src-tauri`'s `hub_runtime` and `remote::server::{supervisor_*_api, voice_api}`.

use std::sync::Arc;
use std::time::Instant;

use axum::extract::Request;
use axum::middleware::Next;
use axum::response::Response;
use axum::routing::{delete, get, post};
use axum::Router;
use ferryx_agent_control_proto::AgentControlOp;
use ferryx_hub_proto::supervisor::panel_contract::FleetSession;
use ferryx_hub_proto::supervisor::recovery::CardError;
use ferryx_remote_gateway::supervisor_bridge::{
    AbsentBotMode, PendingOwnerAnswerHandle, SupervisorGatewayBridge,
};
use futures_util::future::BoxFuture;
use serde_json::Value;
use tokio::sync::broadcast;

use crate::remote::server::{
    live_voice_api, supervisor_api, supervisor_chat_api, supervisor_chat_peer_api,
    supervisor_memory_peer_api, voice_api,
};
use crate::remote::state::RemoteGatewayState;

const SUPERVISOR_CAPABILITIES: &[&str] = &[
    supervisor_api::SUPERVISOR_CAPABILITY,
    supervisor_api::SUPERVISOR_OBSERVE_CAPABILITY,
    supervisor_api::SUPERVISOR_LANE_LIFECYCLE_CAPABILITY,
    supervisor_api::SUPERVISOR_PEER_CAPABILITY,
    supervisor_api::SUPERVISOR_CHAT_PEER_CAPABILITY,
    supervisor_api::SUPERVISOR_MEMORY_SYNC_CAPABILITY,
    supervisor_api::SUPERVISOR_AGENT_MEMORY_SYNC_CAPABILITY,
    supervisor_api::SUPERVISOR_SETTINGS_CAPABILITY,
];

/// Hub-specific per-gateway state stored in [`RemoteGatewayState::supervisor_ext`].
#[derive(Default)]
pub struct SupervisorGatewayExt {
    /// The app-transcript requests running now, one flight per request id.
    pub flights: ferryx_hub::supervisor::transcript::Flights,
    /// Test-only populated supervisor hub: `(pool, owner principal)`. Production reads the
    /// daemon's opened hub instead.
    #[cfg(any(test, feature = "test-support"))]
    pub test_hub: parking_lot::RwLock<Option<(ferryx_hub::goals::SqlitePool, String)>>,
    /// Test-only app conversation standing in for the installed mhc engine.
    #[cfg(any(test, feature = "test-support"))]
    pub test_engine:
        parking_lot::RwLock<Option<Arc<dyn ferryx_hub::supervisor::transcript::AppConversation>>>,
    /// Test-only standing-rule store standing in for the installed one.
    #[cfg(any(test, feature = "test-support"))]
    pub test_rules:
        parking_lot::RwLock<Option<Arc<dyn ferryx_hub::supervisor::panel_contract::RuleStore>>>,
    /// Test-only hub directory whose archive `POST /api/v1/supervisor/adopt-archived` adopts
    /// from; production reads the daemon's hub directory.
    #[cfg(any(test, feature = "test-support"))]
    pub test_hub_dir: parking_lot::RwLock<Option<std::path::PathBuf>>,
}

/// Initializes (on first access) and borrows the hub extension attached to `state`.
pub fn supervisor_ext(state: &RemoteGatewayState) -> &SupervisorGatewayExt {
    ferryx_remote_gateway::supervisor_bridge::register_supervisor_gateway_bridge(Arc::new(
        HubSupervisorGatewayBridge,
    ));
    state.supervisor_ext_or_init(SupervisorGatewayExt::default)
}

/// The hub generation's task that turns a settled goal asked from the phone into one push
/// (`push_policy::report_push`), for the report notices of `supervisor`, that generation's
/// runtime: the generation tracks the task and ends it with its own. The report itself is
/// already in the app transcript.
pub fn spawn_goal_report_push(
    state: &Arc<RemoteGatewayState>,
    supervisor: &ferryx_hub::supervisor::SupervisorRuntime,
) -> tokio::task::JoinHandle<()> {
    let mut notices = supervisor.reports().subscribe();
    let state = Arc::downgrade(state);
    ferryx_foundation::task::spawn(async move {
        loop {
            let notice = match notices.recv().await {
                Ok(notice) => notice,
                Err(broadcast::error::RecvError::Lagged(skipped)) => {
                    tracing::warn!(skipped, "goal report push lagged");
                    continue;
                }
                Err(broadcast::error::RecvError::Closed) => return,
            };
            let Some(state) = state.upgrade() else { return };
            push_goal_report(&state, &notice, Instant::now()).await;
        }
    })
}

/// One push for a goal report routed through [`RemoteGatewayState::push_actor`]. Returns the
/// sends made.
pub async fn push_goal_report(
    state: &Arc<RemoteGatewayState>,
    notice: &ferryx_hub::supervisor::goal_report::ReportNotice,
    now: Instant,
) -> usize {
    let Some(report) =
        ferryx_hub::supervisor::push_policy::report_push(notice, state.panel_shown(now))
    else {
        return 0;
    };
    let state_label = format!("{:?}", notice.state);
    state
        .push_actor()
        .enqueue_goal_report(state, &notice.goal_id, &state_label, &report, now)
        .await
}

fn wrap_pending_answer(
    answer: Option<super::panel_autonomy::PendingOwnerAnswer>,
) -> Option<PendingOwnerAnswerHandle> {
    answer.map(|pending| PendingOwnerAnswerHandle::new(pending.recorded()))
}

/// Production [`SupervisorGatewayBridge`] implementation registered when `feature = "hub"` is
/// compiled in.
pub struct HubSupervisorGatewayBridge;

impl SupervisorGatewayBridge for HubSupervisorGatewayBridge {
    fn supervisor_available(&self) -> bool {
        super::supervisor_available()
    }

    fn supervisor_capabilities(&self) -> &'static [&'static str] {
        SUPERVISOR_CAPABILITIES
    }

    fn mount_routes(
        &self,
        router: Router<Arc<RemoteGatewayState>>,
    ) -> Router<Arc<RemoteGatewayState>> {
        router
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
            .route(
                "/api/v1/voice/live/capabilities",
                get(live_voice_api::http_capabilities),
            )
            .route(
                "/api/v1/voice/live/sessions",
                post(live_voice_api::http_create_session).layer(
                    axum::extract::DefaultBodyLimit::max(
                        live_voice_api::LIVE_VOICE_SESSION_BODY_MAX,
                    ),
                ),
            )
            .route(
                "/api/v1/voice/live/{sessionId}",
                get(live_voice_api::ws_session),
            )
            .route(
                "/api/v1/voice/live/{sessionId}/stop",
                post(live_voice_api::http_stop_session),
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
                "/api/v1/supervisor/project-memory",
                get(supervisor_api::http_project_memory)
                    .post(supervisor_api::http_set_project_memory)
                    .layer(axum::extract::DefaultBodyLimit::max(64 * 1024)),
            )
            .route(
                "/api/v1/supervisor/cron",
                post(supervisor_api::http_cron).layer(axum::extract::DefaultBodyLimit::max(
                    crate::agent_control::policy::AGENT_CONTROL_HTTP_BODY_MAX,
                )),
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
                        crate::remote::machine_protocol::SUPERVISOR_READ_JSON_MAX_BYTES,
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
                get(supervisor_chat_api::http_chat_turn_retired),
            )
            .route(
                "/api/v1/supervisor/chat/threads/{id}/turns",
                post(supervisor_chat_api::http_chat_send_retired),
            )
            .route(
                "/api/v1/supervisor/chat/threads/{id}/turns/{requestId}/cancel",
                post(supervisor_chat_api::http_chat_turn_retired),
            )
            .route(
                "/api/v1/supervisor/chat/threads/{id}/continue",
                post(supervisor_chat_api::http_continue_thread),
            )
            .route(
                "/api/v1/supervisor/chat/outbox",
                get(supervisor_chat_api::http_chat_outbox_retired),
            )
            .route(
                "/api/v1/supervisor/chat/pane",
                post(supervisor_chat_api::http_supervisor_pane).layer(
                    axum::extract::DefaultBodyLimit::max(
                        ferryx_hub_proto::supervisor_chat::SUPERVISOR_PANE_BODY_MAX,
                    ),
                ),
            )
            .route(
                "/api/v1/supervisor/chat/outbox/{requestId}",
                delete(supervisor_chat_api::http_chat_outbox_retired),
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
            )
    }

    fn run_with_admission(&self, request: Request, next: Next) -> BoxFuture<'static, Response> {
        Box::pin(async move {
            super::with_admission(async move {
                let response = next.run(request).await;
                if let Some(failure) = super::admission_override() {
                    return supervisor_api::service_refusal(&failure);
                }
                response
            })
            .await
        })
    }

    fn mark_committed(&self) {
        super::mark_committed();
    }

    fn check_hosted_bot_http<'a>(
        &'a self,
        state: &'a RemoteGatewayState,
        query_supervisor_id: Option<String>,
        body_supervisor_id: Option<String>,
        is_recovery_card: bool,
        absent: AbsentBotMode,
    ) -> BoxFuture<'a, Result<(), Response>> {
        Box::pin(async move {
            let supervisor_id =
                supervisor_api::merge_bot_ids(query_supervisor_id, body_supervisor_id)?;
            let supervisor_id = supervisor_id.as_deref();
            if is_recovery_card || supervisor_id.is_some() {
                let absent = match absent {
                    AbsentBotMode::Hosted => super::AbsentBot::Hosted,
                    AbsentBotMode::Default => super::AbsentBot::Default,
                };
                supervisor_api::require_hosted_bot_http(state, supervisor_id, absent).await?;
            }
            Ok(())
        })
    }

    fn note_lane_keystrokes(&self, session_id: &str, now_ms: u64) {
        super::note_lane_keystrokes(session_id, now_ms);
    }

    fn note_agent_control_input(&self, op: &AgentControlOp) {
        super::note_agent_control_input(op);
    }

    fn note_relay_published(&self) {
        super::note_relay_published();
    }

    fn local_fleet_session<'a>(
        &'a self,
        state: &'a Arc<RemoteGatewayState>,
        session_id: &'a str,
    ) -> BoxFuture<'a, Option<FleetSession>> {
        Box::pin(super::local_fleet_session(state, session_id))
    }

    fn owner_answer_of(&self, op: &AgentControlOp) -> Option<PendingOwnerAnswerHandle> {
        wrap_pending_answer(super::panel_autonomy::owner_answer_of(op))
    }

    fn owner_prompt_answer_of(
        &self,
        session_id: &str,
        prompt_id: &str,
        key: Option<&str>,
    ) -> Option<PendingOwnerAnswerHandle> {
        wrap_pending_answer(super::panel_autonomy::owner_prompt_answer_of(
            session_id, prompt_id, key,
        ))
    }

    fn forwarded_owner_answer_of(
        &self,
        host_id: &str,
        op: &AgentControlOp,
    ) -> Option<PendingOwnerAnswerHandle> {
        wrap_pending_answer(super::panel_autonomy::forwarded_owner_answer_of(
            host_id, op,
        ))
    }

    fn answer_recovery_card<'a>(
        &'a self,
        prompt_id: &'a str,
        option_index: Option<u32>,
    ) -> BoxFuture<'a, Option<Result<(), CardError>>> {
        Box::pin(super::panel_autonomy::answer_recovery_card(
            prompt_id,
            option_index,
        ))
    }

    fn lane_lifecycle_read<'a>(&'a self) -> BoxFuture<'a, Result<(u16, Value), String>> {
        Box::pin(async {
            // Bound cross-host standby forwarding so an offline or sleeping holder never causes
            // `GET /api/v1/workspace/sidebar` to blow past the 15 s remote client timeout.
            match tokio::time::timeout(
                std::time::Duration::from_secs(3),
                super::lane_lifecycle("read", Value::Null),
            )
            .await
            {
                Ok(result) => {
                    result.map_err(|failure| format!("{}: {}", failure.code, failure.message))
                }
                Err(_) => Err("TIMEOUT: lane lifecycle read timed out".to_owned()),
            }
        })
    }

    fn lane_lifecycle_apply<'a>(
        &'a self,
        request: Value,
    ) -> BoxFuture<'a, Result<(u16, Value), String>> {
        Box::pin(async move {
            super::lane_lifecycle("apply", request)
                .await
                .map_err(|failure| format!("{}: {}", failure.code, failure.message))
        })
    }
}
