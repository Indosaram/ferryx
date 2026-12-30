//! Desktop Tauri command shims for the Supervisor view. Orchestration, request builders,
//! response decoders, cron proxy, transcript export, and unit tests live in
//! [`ferryx_hub_runtime::ipc_supervisor`].

use super::error::IpcError;
use crate::daemon::client::DaemonClient;
use crate::daemon::protocol::{
    DaemonRequest, DaemonResponse, SupervisorBotsAction, SupervisorGoalAction, SupervisorReadAction,
};
use std::sync::Arc;

pub use ferryx_hub_runtime::ipc_supervisor::SpawnRequestArgs;

/// Sends a desktop request to the daemon. One naming a bot this machine does not host is sent on
/// to the machine that holds it (D18): the daemon refused it before doing anything.
pub(crate) async fn send(
    client: &DaemonClient,
    request: DaemonRequest,
) -> Result<DaemonResponse, IpcError> {
    ferryx_hub_runtime::ipc_supervisor::send(client, request).await
}

#[tauri::command]
pub async fn cmd_supervisor_snapshot(
    daemon_client: tauri::State<'_, Arc<DaemonClient>>,
    supervisor_id: Option<String>,
) -> Result<serde_json::Value, IpcError> {
    ferryx_hub_runtime::ipc_supervisor::supervisor_snapshot(
        daemon_client.inner().as_ref(),
        supervisor_id,
    )
    .await
}

#[tauri::command]
pub async fn cmd_supervisor_set_paused(
    daemon_client: tauri::State<'_, Arc<DaemonClient>>,
    lane_key: String,
    paused: bool,
    supervisor_id: Option<String>,
) -> Result<bool, IpcError> {
    ferryx_hub_runtime::ipc_supervisor::supervisor_set_paused(
        daemon_client.inner().as_ref(),
        lane_key,
        paused,
        supervisor_id,
    )
    .await
}

/// Hand a running pane to the supervisor as one observed goal; answers the goal's id.
#[tauri::command]
pub async fn cmd_supervisor_hand_over(
    daemon_client: tauri::State<'_, Arc<DaemonClient>>,
    host_id: String,
    session_id: String,
    instruction: String,
    supervisor_id: Option<String>,
) -> Result<String, IpcError> {
    ferryx_hub_runtime::ipc_supervisor::supervisor_hand_over(
        daemon_client.inner().as_ref(),
        host_id,
        session_id,
        instruction,
        supervisor_id,
    )
    .await
}

/// Show or steer one lane's goal contract; returns the supervisor snapshot afterwards.
#[tauri::command]
pub async fn cmd_supervisor_goal(
    daemon_client: tauri::State<'_, Arc<DaemonClient>>,
    request: SupervisorGoalAction,
    supervisor_id: Option<String>,
) -> Result<serde_json::Value, IpcError> {
    ferryx_hub_runtime::ipc_supervisor::supervisor_goal(
        daemon_client.inner().as_ref(),
        request,
        supervisor_id,
    )
    .await
}

/// One unified supervisor request envelope; the daemon derives the actor.
#[tauri::command]
pub async fn cmd_supervisor_request(
    daemon_client: tauri::State<'_, Arc<DaemonClient>>,
    envelope: serde_json::Value,
    supervisor_id: Option<String>,
) -> Result<serde_json::Value, IpcError> {
    ferryx_hub_runtime::ipc_supervisor::supervisor_request(
        daemon_client.inner().as_ref(),
        envelope,
        supervisor_id,
    )
    .await
}

/// The owner's Adopt action on this machine's archived goals (plan todo 13): `goalId` adopts
/// one, none adopts every goal not adopted yet. Each goal goes to the lease holder as a
/// `submit` keyed `archived:<supervisor>:<goal>`, so a repeated Adopt is idempotent.
#[tauri::command]
pub async fn cmd_supervisor_adopt_archived(
    goal_id: Option<String>,
    supervisor_id: Option<String>,
) -> Result<serde_json::Value, IpcError> {
    ferryx_hub_runtime::ipc_supervisor::supervisor_adopt_archived(goal_id, supervisor_id).await
}

/// The open goals of this machine's archived hub that the owner can adopt.
#[tauri::command]
pub async fn cmd_supervisor_adoptable(
    supervisor_id: Option<String>,
) -> Result<serde_json::Value, IpcError> {
    ferryx_hub_runtime::ipc_supervisor::supervisor_adoptable(supervisor_id).await
}

/// A read-only unified supervisor view: one project's conversation page or the memory
/// receipts. Refusals keep their wire code (`SUPERVISOR_UNAVAILABLE`, `MEMORY_*`, ...).
#[tauri::command]
pub async fn cmd_supervisor_read(
    daemon_client: tauri::State<'_, Arc<DaemonClient>>,
    request: SupervisorReadAction,
    supervisor_id: Option<String>,
) -> Result<serde_json::Value, IpcError> {
    ferryx_hub_runtime::ipc_supervisor::supervisor_read(
        daemon_client.inner().as_ref(),
        request,
        supervisor_id,
    )
    .await
}

/// Reach the daemon-owned hub over the same IPC channel as the Supervisor panel.
#[tauri::command]
pub async fn cmd_lane_lifecycle(
    daemon_client: tauri::State<'_, Arc<DaemonClient>>,
    operation: String,
    body: serde_json::Value,
    supervisor_id: Option<String>,
) -> Result<Option<serde_json::Value>, IpcError> {
    ferryx_hub_runtime::ipc_supervisor::lane_lifecycle(
        daemon_client.inner().as_ref(),
        operation,
        body,
        supervisor_id,
    )
    .await
}

/// Proxy allow-listed cron preset, job, and run requests to the local Ferryx hub HTTP API.
#[tauri::command]
pub async fn cmd_hub_cron(
    method: String,
    path: String,
    body: Option<serde_json::Value>,
    supervisor_id: Option<String>,
) -> Result<serde_json::Value, IpcError> {
    ferryx_hub_runtime::ipc_supervisor::hub_cron(method, path, body, supervisor_id).await
}

/// The panel's "Export transcript" on the desktop: the transcript text the panel read from the
/// app transcript is saved to the Downloads folder; the reply is the saved path.
#[tauri::command]
pub async fn cmd_supervisor_transcript_export(
    file_name: String,
    text: String,
) -> Result<String, IpcError> {
    ferryx_hub_runtime::ipc_supervisor::supervisor_transcript_export(
        file_name,
        text,
        dirs::download_dir(),
    )
    .await
}

/// One owner message from the panel composer: the supervisor answers on the `app` channel and
/// both are stored in the app transcript. Returns `{owner, reply, replayed}`.
#[tauri::command]
pub async fn cmd_supervisor_converse(
    daemon_client: tauri::State<'_, Arc<DaemonClient>>,
    text: String,
    mentions: Vec<String>,
    request_id: String,
    question_id: Option<String>,
    supervisor_id: Option<String>,
) -> Result<serde_json::Value, IpcError> {
    ferryx_hub_runtime::ipc_supervisor::supervisor_converse(
        daemon_client.inner().as_ref(),
        text,
        mentions,
        request_id,
        question_id,
        supervisor_id,
    )
    .await
}

/// The shared supervisor SetupStatus.
#[tauri::command]
pub async fn cmd_supervisor_setup_status(
    daemon_client: tauri::State<'_, Arc<DaemonClient>>,
    supervisor_id: Option<String>,
) -> Result<serde_json::Value, IpcError> {
    ferryx_hub_runtime::ipc_supervisor::supervisor_setup_status(
        daemon_client.inner().as_ref(),
        supervisor_id,
    )
    .await
}

/// The Supervisor panel snapshot (`PanelSnapshot`, camelCase): sessions, handling, log, rules,
/// decisions, the pause flag and `setupRequired` when no hub runs.
#[tauri::command]
pub async fn cmd_supervisor_panel(
    daemon_client: tauri::State<'_, Arc<DaemonClient>>,
    supervisor_id: Option<String>,
) -> Result<serde_json::Value, IpcError> {
    ferryx_hub_runtime::ipc_supervisor::supervisor_panel(
        daemon_client.inner().as_ref(),
        supervisor_id,
    )
    .await
}

/// The pull-request lane (`PrLane`, camelCase): PRs ordered by who acts next, and the outage
/// cause when `gh` failed. Read the same way the panel reads it, from the daemon's hub.
#[tauri::command]
pub async fn cmd_supervisor_prs(
    daemon_client: tauri::State<'_, Arc<DaemonClient>>,
    supervisor_id: Option<String>,
) -> Result<serde_json::Value, IpcError> {
    ferryx_hub_runtime::ipc_supervisor::supervisor_prs(
        daemon_client.inner().as_ref(),
        supervisor_id,
    )
    .await
}

/// Open an agent pane (agent control `Spawn`), optionally as a child of a session and with a
/// prompt delivered once it first reads idle. `request_id` makes a retry deduplicate.
#[tauri::command]
pub async fn cmd_agent_spawn(
    daemon_client: tauri::State<'_, Arc<DaemonClient>>,
    args: SpawnRequestArgs,
) -> Result<serde_json::Value, IpcError> {
    ferryx_hub_runtime::ipc_supervisor::agent_spawn(daemon_client.inner().as_ref(), args).await
}

/// Deliver text to a live agent pane on this machine (agent control `Deliver`). `request_id`
/// makes a retry deduplicate, so the same send is never typed into the pane twice. The reply is
/// `{ delivery }` with its stage; `observe_ms: 0` waits the default turn-start deadline.
#[tauri::command]
pub async fn cmd_agent_deliver(
    daemon_client: tauri::State<'_, Arc<DaemonClient>>,
    session_id: String,
    text: String,
    request_id: String,
) -> Result<serde_json::Value, IpcError> {
    ferryx_hub_runtime::ipc_supervisor::agent_deliver(
        daemon_client.inner().as_ref(),
        session_id,
        text,
        request_id,
    )
    .await
}

/// One team-machine operation on this machine's daemon (`triage`, `inboxAnswer`,
/// `clearUnknownDraft`, ...), its camelCase body exactly what
/// `POST /api/v1/agent-control/team/{op}` takes. The reply is the daemon's result as is.
/// `supervisor_id` names a bot held elsewhere whose panel showed the ask: an inbox answer or
/// cancel this machine's inbox does not hold goes to that bot's holder.
#[tauri::command]
pub async fn cmd_agent_control_team(
    daemon_client: tauri::State<'_, Arc<DaemonClient>>,
    op: String,
    body: serde_json::Value,
    supervisor_id: Option<String>,
) -> Result<serde_json::Value, IpcError> {
    ferryx_hub_runtime::ipc_supervisor::agent_control_team(
        daemon_client.inner().as_ref(),
        op,
        body,
        supervisor_id,
    )
    .await
}

/// Runs automatic supervisor setup in the daemon-hosted hub; returns the fresh SetupStatus.
#[tauri::command]
pub async fn cmd_supervisor_setup_run(
    daemon_client: tauri::State<'_, Arc<DaemonClient>>,
    import_memory: bool,
    projects: Vec<crate::hub_runtime::SetupProject>,
    supervisor_id: Option<String>,
) -> Result<serde_json::Value, IpcError> {
    ferryx_hub_runtime::ipc_supervisor::supervisor_setup_run(
        daemon_client.inner().as_ref(),
        import_memory,
        projects,
        supervisor_id,
    )
    .await
}

/// Every supervised project with its "give my project decisions to agents" switch:
/// `{projects: [{projectId, name, repoIdentity, enabled, items}]}`.
#[tauri::command]
pub async fn cmd_supervisor_project_memory(
    daemon_client: tauri::State<'_, Arc<DaemonClient>>,
    supervisor_id: Option<String>,
) -> Result<serde_json::Value, IpcError> {
    ferryx_hub_runtime::ipc_supervisor::supervisor_project_memory(
        daemon_client.inner().as_ref(),
        supervisor_id,
    )
    .await
}

/// Turns one project's switch on or off; answers the fresh list.
#[tauri::command]
pub async fn cmd_supervisor_set_project_memory(
    daemon_client: tauri::State<'_, Arc<DaemonClient>>,
    repo_identity: String,
    enabled: bool,
    supervisor_id: Option<String>,
) -> Result<serde_json::Value, IpcError> {
    ferryx_hub_runtime::ipc_supervisor::supervisor_set_project_memory(
        daemon_client.inner().as_ref(),
        repo_identity,
        enabled,
        supervisor_id,
    )
    .await
}

/// Adopts every adoptable legacy lane as the owner: {adopted: [lane], refused: [{lane, code, message}]}.
#[tauri::command]
pub async fn cmd_supervisor_adopt_all(
    daemon_client: tauri::State<'_, Arc<DaemonClient>>,
    supervisor_id: Option<String>,
) -> Result<serde_json::Value, IpcError> {
    ferryx_hub_runtime::ipc_supervisor::supervisor_adopt_all(
        daemon_client.inner().as_ref(),
        supervisor_id,
    )
    .await
}

/// Stop one session. Straight to agent control (the provider's interrupt key), never through
/// the hub or the engine.
#[tauri::command]
pub async fn cmd_session_stop(
    daemon_client: tauri::State<'_, Arc<DaemonClient>>,
    session_ref: String,
    supervisor_id: Option<String>,
) -> Result<serde_json::Value, IpcError> {
    ferryx_hub_runtime::ipc_supervisor::session_stop(
        daemon_client.inner().as_ref(),
        session_ref,
        supervisor_id,
    )
    .await
}

/// The owner dismissed one session's attention (an Inbox row): its current episode is marked
/// read on the computer that owns the session, so it stays read after a reload or restart and
/// on every other client.
#[tauri::command]
pub async fn cmd_session_acknowledge(
    daemon_client: tauri::State<'_, Arc<DaemonClient>>,
    session_ref: String,
    expected_episode: Option<String>,
) -> Result<(), IpcError> {
    ferryx_hub_runtime::ipc_supervisor::session_acknowledge(
        daemon_client.inner().as_ref(),
        session_ref,
        expected_episode,
    )
    .await
}

/// The owner answers a decision card. No answer gate: it is the owner's own answer.
#[tauri::command]
pub async fn cmd_supervisor_answer(
    daemon_client: tauri::State<'_, Arc<DaemonClient>>,
    session_ref: String,
    prompt_id: String,
    screen_revision: String,
    option_index: Option<u32>,
    custom_text: Option<String>,
    supervisor_id: Option<String>,
) -> Result<serde_json::Value, IpcError> {
    ferryx_hub_runtime::ipc_supervisor::supervisor_answer(
        daemon_client.inner().as_ref(),
        session_ref,
        prompt_id,
        screen_revision,
        option_index,
        custom_text,
        supervisor_id,
    )
    .await
}

/// Pause (`true`) or resume (`false`) every supervisor action at once.
#[tauri::command]
pub async fn cmd_supervisor_pause(
    daemon_client: tauri::State<'_, Arc<DaemonClient>>,
    paused: bool,
    supervisor_id: Option<String>,
) -> Result<serde_json::Value, IpcError> {
    ferryx_hub_runtime::ipc_supervisor::supervisor_pause(
        daemon_client.inner().as_ref(),
        paused,
        supervisor_id,
    )
    .await
}

/// The persisted supervisor settings; with `enabled` set, the owner turns the supervisor on or
/// off first. The reply's `enabled` is true only for the owner home that turned it on.
#[tauri::command]
pub async fn cmd_supervisor_settings(
    daemon_client: tauri::State<'_, Arc<DaemonClient>>,
    enabled: Option<bool>,
    supervisor_id: Option<String>,
) -> Result<serde_json::Value, IpcError> {
    ferryx_hub_runtime::ipc_supervisor::supervisor_settings(
        daemon_client.inner().as_ref(),
        enabled,
        supervisor_id,
    )
    .await
}

/// Undo one action-log entry through its undo handle.
#[tauri::command]
pub async fn cmd_supervisor_action_undo(
    daemon_client: tauri::State<'_, Arc<DaemonClient>>,
    id: i64,
    supervisor_id: Option<String>,
) -> Result<serde_json::Value, IpcError> {
    ferryx_hub_runtime::ipc_supervisor::supervisor_action_undo(
        daemon_client.inner().as_ref(),
        id,
        supervisor_id,
    )
    .await
}

/// The account's supervisor bots, their holders and the bot this machine hosts, or one change to
/// them: `action` is a `SupervisorBotsAction` (`{"action": "host", "supervisorId": "work"}`).
/// The daemon runs it, so a switch goes on when the window that asked is closed.
#[tauri::command]
pub async fn cmd_supervisor_bots(
    daemon_client: tauri::State<'_, Arc<DaemonClient>>,
    request: SupervisorBotsAction,
) -> Result<serde_json::Value, IpcError> {
    ferryx_hub_runtime::ipc_supervisor::supervisor_bots(daemon_client.inner().as_ref(), request)
        .await
}

/// The setup card's "start the supervisor", as `ferryx hub start` does; the daemon is never
/// restarted, so live PTY sessions stay up. Returns whether this call started the hub (`false`
/// when it already ran). Unix sends `start` on the local hub control socket. Without one
/// (Windows) the daemon starts it in process (`SupervisorHubStart`); an older daemon that does
/// not know that request falls back to the control socket, which refuses as `UNSUPPORTED`.
#[tauri::command]
pub async fn cmd_supervisor_start(
    daemon_client: tauri::State<'_, Arc<DaemonClient>>,
    supervisor_id: Option<String>,
) -> Result<bool, IpcError> {
    ferryx_hub_runtime::ipc_supervisor::supervisor_start(
        daemon_client.inner().as_ref(),
        supervisor_id,
    )
    .await
}

/// Start work in a project from the panel's "+" or composer. Admitted as the owner through the
/// existing dispatch path; the work narrows to what the owner chose, never widens.
#[tauri::command]
pub async fn cmd_supervisor_dispatch(
    daemon_client: tauri::State<'_, Arc<DaemonClient>>,
    project_id: String,
    title: String,
    instruction: String,
    requirements: Vec<ferryx_hub::goals::contract::RequirementSpec>,
    host_id: Option<String>,
    session_id: Option<String>,
    supervisor_id: Option<String>,
) -> Result<serde_json::Value, IpcError> {
    ferryx_hub_runtime::ipc_supervisor::supervisor_dispatch(
        daemon_client.inner().as_ref(),
        project_id,
        title,
        instruction,
        requirements,
        host_id,
        session_id,
        supervisor_id,
    )
    .await
}
