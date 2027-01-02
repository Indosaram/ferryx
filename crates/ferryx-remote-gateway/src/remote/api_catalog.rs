//! The gateway's self-description: `GET /llms.txt` serves the hand-written protocol document
//! (`docs/api/llms.md`) and `GET /api/help` serves [`routes`], the one catalog of every route
//! `create_remote_router` mounts. Both are unauthenticated, read only static data and never
//! echo the request. `api_catalog_tests.rs` fails when the router and this catalog disagree.

use axum::http::header;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Serialize;

pub const LLMS_TXT_PATH: &str = "/llms.txt";
pub const API_HELP_PATH: &str = "/api/help";

/// Gateway API version: `version` in `/api/help` and `apiVersion` in `/api/v1/capabilities`.
pub const GATEWAY_API_VERSION: u32 = 1;

pub const LLMS_TXT: &str = include_str!("../../../../docs/api/llms.md");

/// The credential a route requires.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum RouteAuth {
    /// No credential.
    None,
    /// Device bearer in `Authorization`.
    Device,
    /// WebSocket: a single-use socket ticket in `?ticket=`, or the bearer header.
    Ticket,
    /// The Noise attach handshake against the machine attach key.
    AttachKey,
}

#[derive(Debug, Clone, Copy, Serialize)]
pub struct RouteEntry {
    pub method: &'static str,
    pub path: &'static str,
    pub auth: RouteAuth,
    pub description: &'static str,
}

const fn route(
    method: &'static str,
    path: &'static str,
    auth: RouteAuth,
    description: &'static str,
) -> RouteEntry {
    RouteEntry {
        method,
        path,
        auth,
        description,
    }
}

use RouteAuth::{AttachKey, Device, None as Open, Ticket};

#[rustfmt::skip]
const ROUTES: &[RouteEntry] = &[
    // Discovery
    route("GET", LLMS_TXT_PATH, Open, "Markdown protocol document for this gateway."),
    route("GET", API_HELP_PATH, Open, "JSON catalog of every gateway route."),
    route("GET", "/api/v1/health", Open, "Liveness probe."),
    route("GET", "/api/v1/capabilities", Device, "Capability document: apiVersion, schema, daemonEpoch, platform, device scope and permission, capability ids, limits."),
    // Pairing, devices, tickets
    route("POST", "/api/v1/pair/exchange", Open, "Trade a single-use grant for a device token."),
    route("GET", "/api/v1/devices", Device, "List paired devices."),
    route("POST", "/api/v1/devices/{id}/revoke", Device, "Revoke a paired device."),
    route("POST", "/api/v1/devices/{id}/permission", Device, "Lower a device's permission to view (Control devices only)."),
    route("POST", "/api/v1/socket-ticket", Device, "Mint a single-use, 30-second ticket for one WebSocket upgrade."),
    route("GET", "/api/v1/attach", AttachKey, "WebSocket: end-to-end attach channel (Noise IK handshake)."),
    route("POST", "/api/v1/direct/offer", Device, "Negotiate a direct peer connection (machine Control devices)."),
    route("POST", "/api/v1/direct/webrtc/offer", Device, "Negotiate a WebRTC direct peer connection over an authenticated attach session (machine Control devices)."),
    // Terminals and sessions
    route("GET", "/api/v1/sessions", Device, "List terminal sessions."),
    route("POST", "/api/v1/sessions", Device, "Create a terminal session."),
    route("GET", "/api/v1/sessions/{sessionId}", Device, "Session detail."),
    route("DELETE", "/api/v1/sessions/{sessionId}", Device, "Close a session."),
    route("POST", "/api/v1/sessions/{sessionId}/stop", Device, "Send the provider's interrupt key to an agent session."),
    route("POST", "/api/v1/sessions/{sessionId}/restore", Device, "Retry restoring a failed or interrupted pane (machine Control devices)."),
    route("GET", "/api/v1/terminal/{sessionId}", Ticket, "WebSocket: terminal output and input, resumable with daemonEpoch and afterSequence. render=grid sends screen frames; frames carrying search answer the search and searchJump controls."),
    route("GET", "/api/v1/terminal/preferences", Device, "Terminal preferences."),
    route("GET", "/api/v1/events", Ticket, "WebSocket: workspace and session event stream."),
    // Workspaces, files, worktrees
    route("GET", "/api/v1/workspace/state", Device, "Workspace state: projects, active selection, worktrees, sessions."),
    route("GET", "/api/v1/workspace/projects", Device, "List registered projects."),
    route("POST", "/api/v1/workspace/projects", Device, "Register a project."),
    route("DELETE", "/api/v1/workspace/projects/{workspaceId}", Device, "Unregister a project."),
    route("GET", "/api/v1/workspace/sidebar", Device, "Desktop sidebar model with lifecycle state."),
    route("GET", "/api/v1/workspace/layout", Device, "Read the shared layout (long-poll)."),
    route("PUT", "/api/v1/workspace/layout", Device, "Write the shared layout."),
    route("GET", "/api/v1/workspace/view", Device, "Read worktree order and pane marks (long-poll)."),
    route("PUT", "/api/v1/workspace/view", Device, "Write worktree order and mark panes read."),
    route("GET", "/api/v1/workspace/operations/{requestId}", Device, "Status of a workspace operation."),
    route("POST", "/api/v1/workspace/select", Device, "Request a desktop workspace selection."),
    route("POST", "/api/v1/workspace/selection", Device, "Request a desktop workspace selection (alias)."),
    route("POST", "/api/v1/workspace/paste-upload", Device, "Upload pasted content to the host."),
    route("POST", "/api/v1/workspace/file-read", Device, "Read one byte range of a host file."),
    route("POST", "/api/v1/workspace/worktree-file-read", Device, "Read one file inside a session's worktree, read-only and jailed to it."),
    route("POST", "/api/v1/workspace/worktree-file-stream-open", Device, "Open a capability-token HTTP Range stream for a media file inside a session's worktree."),
    route("GET", "/api/v1/workspace/worktree-file-stream/{token}", Device, "Stream byte ranges of an opened worktree media file (GET/HEAD)."),
    route("DELETE", "/api/v1/workspace/worktree-file-stream/{token}", Device, "Revoke an opened worktree media stream."),
    route("POST", "/api/v1/workspace/file-write", Device, "Write one byte range of a host file."),
    route("POST", "/api/v1/workspace/file-list", Device, "List one page of a host directory."),
    route("POST", "/api/v1/workspace/file-mkdir", Device, "Create a host directory."),
    route("GET", "/api/v1/workspace/worktrees", Device, "List worktrees."),
    route("POST", "/api/v1/workspace/worktrees", Device, "Create a worktree."),
    route("DELETE", "/api/v1/workspace/worktrees", Device, "Delete a worktree."),
    route("GET", "/api/v1/workspace/worktrees/status", Device, "Worktree status."),
    route("POST", "/api/v1/workspace/worktrees/restore", Device, "Restore a retired worktree."),
    route("POST", "/api/v1/workspace/worktrees/lane", Device, "Pin, settle, snooze, archive or reactivate a worktree row."),
    route("POST", "/api/v1/workspace/sessions/{sessionId}/agent-state/reset", Device, "Reset a terminal's agent state."),
    route("DELETE", "/api/v1/workspace/ssh-worktrees", Device, "Permanently delete an SSH worktree."),
    route("GET", "/api/v1/workspace/ssh-worktrees/status", Device, "What deleting an SSH worktree would discard."),
    route("GET", "/api/v1/workspace/dag", Ticket, "WebSocket: DAG stream (machine Control devices)."),
    route("GET", "/api/v1/fs/directories", Device, "Read-only directory browse."),
    route("GET", "/api/v1/fs/repositories", Device, "Repository discovery."),
    route("GET", "/api/v1/resources", Device, "This machine's resource sample."),
    route("GET", "/api/v1/resources/processes", Device, "On-demand process list for this machine or one session (machine Control devices)."),
    route("POST", "/api/v1/resources/processes/kill", Device, "Force-terminate a non-protected process by PID and optional start time (machine Control devices)."),
    route("GET", "/api/v1/themes", Device, "Published themes."),
    route("GET", "/api/v1/themes/{themeId}/background", Device, "A theme's background image."),
    // Agents
    route("GET", "/api/v1/agent-history/{sessionId}", Device, "Agent history of one session."),
    route("GET", "/api/v1/agent-history/search", Device, "Search this host's indexed agent history."),
    route("GET", "/api/v1/agent-history/read", Device, "Read one paginated past conversation by entryKey."),
    route("GET", "/api/v1/agent-control/sessions", Device, "List agent sessions."),
    route("GET", "/api/v1/agent-control/events", Device, "Agent-control event feed."),
    route("GET", "/api/v1/agent-control/turn-result", Device, "Outcome of a delivered message."),
    route("POST", "/api/v1/agent-control/close-request", Device, "Close an unanswered request id."),
    route("GET", "/api/v1/agent-control/sessions/{sessionId}", Device, "Read one agent session."),
    route("GET", "/api/v1/agent-control/sessions/{sessionId}/wait", Device, "Wait for an agent session to change."),
    route("POST", "/api/v1/agent-control/wait-multi", Device, "Wait for any or all listed agent sessions to change."),
    route("POST", "/api/v1/agent-control/sessions/{sessionId}/ack", Device, "Acknowledge an agent outcome."),
    route("POST", "/api/v1/agent-control/sessions/{sessionId}/send", Device, "Send input to an agent session."),
    route("POST", "/api/v1/agent-control/sessions/{sessionId}/answer", Device, "Answer an agent prompt."),
    route("POST", "/api/v1/agent-control/sessions/{sessionId}/stop", Device, "Stop an agent session."),
    route("POST", "/api/v1/agent-control/sessions/{sessionId}/triage", Device, "Triage an agent session."),
    route("POST", "/api/v1/agent-control/sessions/{sessionId}/scheduled-send", Device, "Schedule input for an agent session."),
    route("POST", "/api/v1/agent-control/spawn", Device, "Open an agent pane on this machine."),
    route("POST", "/api/v1/agent-control/team/{opName}", Device, "Team-machine agent-control operation."),
    route("POST", "/api/v1/agent-control/inbox", Device, "Post an inbox ask."),
    route("POST", "/api/v1/agent-control/inbox/secret", Device, "Post an ask whose answer is sealed to the asker."),
    route("POST", "/api/v1/agent-control/inbox/{askId}/answer", Device, "Answer an inbox ask."),
    route("POST", "/api/v1/agent-control/inbox/{askId}/cancel", Device, "Cancel an inbox ask."),
    route("GET", "/api/v1/agent-accounts", Device, "This host's agent account profiles."),
    route("POST", "/api/v1/agent-accounts/toggle", Device, "Enable or disable an agent account profile."),
    // Supervisor
    route("GET", "/api/v1/supervisor", Device, "Supervisor snapshot."),
    route("GET", "/api/v1/supervisor/panel", Device, "Whole supervisor panel (owner only)."),
    route("GET", "/api/v1/supervisor/prs", Device, "Pull-request lane (owner only)."),
    route("GET", "/api/v1/fleet/sessions", Device, "This computer's sessions in the fleet shape (owner only)."),
    route("POST", "/api/v1/supervisor/start", Device, "Start the stopped hub."),
    route("GET", "/api/v1/supervisor/bots", Device, "The account's supervisor bots with holder machine and state."),
    route("POST", "/api/v1/supervisor/bots", Device, "Create a supervisor bot."),
    route("POST", "/api/v1/supervisor/bots/unhost", Device, "Stop hosting this machine's supervisor bot."),
    route("POST", "/api/v1/supervisor/bots/{id}/{verb}", Device, "Rename, host, move or delete one supervisor bot, or stop or start its supervisor session."),
    route("POST", "/api/v1/supervisor/release-to", Device, "Release the supervisor to a move target."),
    route("GET", "/api/v1/supervisor/checkpoint", Device, "Newest supervisor checkpoint archive."),
    route("POST", "/api/v1/supervisor/adopt-archived", Device, "Adopt goals of an archived supervisor."),
    route("POST", "/api/v1/supervisor/fence", Device, "Raise this machine's supervisor fence."),
    route("GET", "/api/v1/supervisor/setup", Device, "Supervisor setup status."),
    route("POST", "/api/v1/supervisor/setup", Device, "Run supervisor setup."),
    route("POST", "/api/v1/supervisor/adopt-all", Device, "Adopt every adoptable legacy lane."),
    route("GET", "/api/v1/supervisor/project-memory", Device, "Per-project decision switches (owner only)."),
    route("POST", "/api/v1/supervisor/project-memory", Device, "Turn one project's decision switch (owner only)."),
    route("POST", "/api/v1/supervisor/cron", Device, "Cron automations of the hub (owner only)."),
    route("POST", "/api/v1/supervisor/request", Device, "Unified supervisor request envelope."),
    route("GET", "/api/v1/supervisor/conversation", Device, "Supervisor conversation for a project."),
    route("POST", "/api/v1/supervisor/converse", Device, "Send an owner message to the supervisor."),
    route("GET", "/api/v1/supervisor/transcript", Device, "One page of the app transcript."),
    route("GET", "/api/v1/supervisor/memory", Device, "Owner's native memory receipts."),
    route("POST", "/api/v1/supervisor/memory", Device, "Teach or forget a memory."),
    route("POST", "/api/v1/supervisor/pause", Device, "Pause the supervisor."),
    route("POST", "/api/v1/supervisor/decisions/{sessionRef}/answer", Device, "Answer a pending decision."),
    route("POST", "/api/v1/supervisor/actions/{id}/undo", Device, "Undo one supervisor action."),
    route("POST", "/api/v1/supervisor/observe", Device, "A standby's observation of its own panes."),
    route("POST", "/api/v1/supervisor/lane-lifecycle", Device, "Forward a lane-lifecycle operation to the holder."),
    route("POST", "/api/v1/supervisor/peer/read", Device, "A same-account standby desktop reads one supervisor view from the holder (attach channel only)."),
    route("POST", "/api/v1/supervisor/peer/converse", Device, "A same-account standby desktop sends an owner message to the holder's supervisor (attach channel only)."),
    route("POST", "/api/v1/supervisor/peer/control", Device, "A same-account standby desktop sends one panel control to the holder (attach channel only)."),
    route("POST", "/api/v1/supervisor/peer/chat", Device, "A same-account standby runs one supervisor chat op on the holder (attach channel only)."),
    route("POST", "/api/v1/supervisor/peer/memory-sync", Device, "One synced-memory exchange round between machines of the account (attach channel only)."),
    // Supervisor chat (device routes)
    route("GET", "/api/v1/supervisor/chat/threads", Device, "List supervisor chat threads."),
    route("POST", "/api/v1/supervisor/chat/threads", Device, "Create a supervisor chat thread."),
    route("GET", "/api/v1/supervisor/chat/threads/{id}", Device, "One chat thread with its turns and folded child threads."),
    route("POST", "/api/v1/supervisor/chat/threads/{id}/children", Device, "Create a delegated child thread."),
    route("GET", "/api/v1/supervisor/chat/threads/{id}/events", Device, "A chat thread's synced session events."),
    route("GET", "/api/v1/supervisor/chat/threads/{id}/stream", Device, "Resume a supervisor chat thread's live frame ring from afterSeq."),
    route("POST", "/api/v1/supervisor/chat/threads/{id}/turns", Device, "Send one turn (requestId required); a standby may queue it."),
    route("POST", "/api/v1/supervisor/chat/threads/{id}/turns/{requestId}/cancel", Device, "Cancel an in-flight supervisor chat turn."),
    route("POST", "/api/v1/supervisor/chat/threads/{id}/continue", Device, "Continue a History thread in an ordinary agent pane on the holder."),
    route("GET", "/api/v1/supervisor/chat/outbox", Device, "This machine's queued and failed chat sends."),
    route("POST", "/api/v1/supervisor/chat/pane", Device, "The chat of the supervisor's pane sessions."),
    route("DELETE", "/api/v1/supervisor/chat/outbox/{requestId}", Device, "Discard one queued or failed chat send."),
    route("GET", "/api/v1/supervisor/harnesses", Device, "Registered supervisor harnesses (read-only)."),
    route("GET", "/api/v1/supervisor/harnesses/discover", Device, "Harness CLIs found on the holder's PATH."),
    route("GET", "/api/v1/supervisor/mcp-servers", Device, "Configured supervisor MCP servers (read-only)."),
    route("GET", "/api/v1/supervisor/runtime-stamps", Device, "Runtime stamps of recent turns."),
    route("GET", "/api/v1/supervisor/memories", Device, "Search this machine's synced memory."),
    route("POST", "/api/v1/supervisor/memories", Device, "Remember one synced memory."),
    route("DELETE", "/api/v1/supervisor/memories/{id}", Device, "Forget one synced memory."),
    // Reference chat
    route("GET", "/api/v1/reference-chat/{sessionId}/history", Device, "Reference-chat history."),
    route("GET", "/api/v1/reference-chat/{sessionId}/payload", Device, "One transcript part by opaque ref."),
    route("GET", "/api/v1/reference-chat/{sessionId}/image", Device, "One transcript image by opaque ref."),
    route("GET", "/api/v1/reference-chat/{sessionId}/workspace-files", Device, "Search relative files inside the pane's working directory."),
    route("GET", "/api/v1/reference-chat/{sessionId}/screen", Device, "Current screen of the pane."),
    route("POST", "/api/v1/reference-chat/{sessionId}/acknowledge-outcome", Device, "Acknowledge an agent outcome."),
    route("GET", "/api/v1/reference-chat/{sessionId}/prompt", Device, "Pending prompt card, or null."),
    route("POST", "/api/v1/reference-chat/{sessionId}/prompt/resolve", Device, "Dismiss an ambiguous pending prompt card."),
    route("POST", "/api/v1/reference-chat/{sessionId}/submit", Device, "Submit a turn."),
    route("POST", "/api/v1/reference-chat/{sessionId}/queue", Device, "List, queue and change the pane's queued messages."),
    route("POST", "/api/v1/reference-chat/{sessionId}/stop", Device, "Stop the running turn."),
    route("POST", "/api/v1/reference-chat/{sessionId}/answer", Device, "Answer the prompt card."),
    route("POST", "/api/v1/reference-chat/{sessionId}/control", Device, "Apply a composer control."),
    route("POST", "/api/v1/reference-chat/{sessionId}/files", Device, "Stage a file for the next turn."),
    route("GET", "/api/v1/reference-chat/{sessionId}/files", Device, "List staged files."),
    route("GET", "/api/v1/reference-chat/{sessionId}/files/{fileId}", Device, "Preview a staged file."),
    route("DELETE", "/api/v1/reference-chat/{sessionId}/files/{fileId}", Device, "Delete a staged file."),
    // Browser
    route("GET", "/api/v1/browser/sessions", Device, "List remote browser sessions."),
    route("POST", "/api/v1/browser/sessions", Device, "Open a headless browser tab (Control devices)."),
    route("DELETE", "/api/v1/browser/sessions/{browserId}", Device, "Close a headless browser tab (Control devices)."),
    route("GET", "/api/v1/browser/profiles", Device, "List headless browser profiles (Control devices)."),
    route("GET", "/api/v1/browser/engine", Device, "Headless browser engine install status (Control devices)."),
    route("POST", "/api/v1/browser/engine/install", Device, "Install the headless browser engine (Control devices)."),
    route("POST", "/api/v1/browser/command", Device, "Run one whitelisted browser command."),
    route("GET", "/api/v1/browser/identify", Device, "Identify the browser session."),
    route("POST", "/api/v1/browser/login-handoff", Device, "Receive one sealed, signed, single-use site login handoff (machine Control devices)."),
    route("GET", "/api/v1/browser/agent", Ticket, "WebSocket: browser agent automation stream (machine Control devices)."),
    route("POST", "/api/v1/browser/{browserId}/request-help", Device, "Request human handoff on a browser tab (Control devices)."),
    route("POST", "/api/v1/browser/{browserId}/done-handoff", Device, "Complete or cancel a browser handoff (Control devices)."),
    route("GET", "/api/v1/browser/{browserId}/handoff-status", Device, "Read current browser handoff status (Control devices)."),
    route("GET", "/api/v1/browser/{browserId}", Ticket, "WebSocket: browser screencast and input."),
    // Machine channels
    route("GET", "/api/v1/cloud/socket", Ticket, "WebSocket: raw forward to the host's RPC socket (machine Control devices)."),
    route("GET", "/api/v1/exec/stream", Ticket, "WebSocket: run one non-interactive command and stream its output (machine Control devices)."),
    route("POST", "/api/v1/exec/jobs", Device, "Spawn a detached async remote command job (machine Control devices)."),
    route("GET", "/api/v1/exec/jobs/{id}", Device, "Poll status, exit code, elapsed ms, and output cursor for a detached exec job (machine Control devices)."),
    route("DELETE", "/api/v1/exec/jobs/{id}", Device, "Terminate (if running) and reclaim a detached exec job (machine Control devices)."),
    route("GET", "/api/v1/exec/jobs/{id}/output", Device, "Read incremental bounded stdout/stderr output from a detached exec job (machine Control devices)."),
    route("POST", "/api/v1/exec/jobs/{id}/signal", Device, "Send INT/TERM/KILL signal to a running detached exec job (machine Control devices)."),
    route("GET", "/api/v1/tunnel/tcp", Ticket, "WebSocket: TCP port forward from the host (machine Control devices)."),
    route("GET", "/api/v1/tunnel/ssh", Ticket, "WebSocket: built-in SSHv2 server (shell, exec, sftp, port forwards) for OpenSSH clients (machine Control devices)."),
    // Vault
    route("POST", "/api/v1/vault/join", Device, "Record a pending vault join."),
    route("POST", "/api/v1/vault/join/approve", Device, "Approve a pending vault join."),
    route("POST", "/api/v1/vault/join/auto", Device, "Enroll the paired machine's vault device."),
    route("GET", "/api/v1/vault/devices/introduction", Device, "This host's signed vault device registry."),
    route("POST", "/api/v1/vault/devices/introduce", Device, "Apply a peer's signed vault device registry."),
    route("POST", "/api/v1/vault/join/reject", Device, "Reject a pending vault join."),
    route("POST", "/api/v1/vault/sync/apply", Device, "Merge one signed vault batch."),
    route("GET", "/api/v1/vault/sync/snapshot", Device, "Signed batches of every live vault item."),
    route("POST", "/api/v1/vault/device/remove", Device, "Remove a vault device."),
    route("GET", "/api/v1/vault/policy", Device, "Fetch this host's sealed synced vault policy (Control devices)."),
    route("POST", "/api/v1/vault/policy", Device, "Apply a peer's sealed synced vault policy (Control devices)."),
    route("GET", "/api/v1/vault/approvals", Device, "Pending vault approvals."),
    route("POST", "/api/v1/vault/approvals/answer", Device, "Answer a pending vault approval with a signed decision."),
    route("GET", "/api/v1/vault/approvals/pending", Device, "List pending remote-eligible vault and browser approvals (machine Control devices)."),
    route("POST", "/api/v1/vault/approvals/{approval_id}/decide", Device, "Submit a signed remote approval decision (machine Control devices)."),
    route("POST", "/api/v1/vault/approver", Device, "Ask the owner to accept this phone as a vault approver."),
    route("POST", "/api/v1/vault/use", Device, "Use this machine's vault for a paired machine."),
    // Push
    route("POST", "/api/v1/push/test", Device, "Send a test push to the calling device."),
    route("POST", "/api/v1/push/session-mute", Device, "Mute or unmute push for one session."),
    route("POST", "/api/v1/push/panel-presence", Device, "Report whether the client shows the panel."),
    route("POST", "/api/v1/push/apns", Device, "Register an APNs device token."),
    route("POST", "/api/v1/push/apns/unsubscribe", Device, "Remove an APNs device token."),
    route("POST", "/api/v1/push/fcm", Device, "Register an FCM device token."),
    route("POST", "/api/v1/push/fcm/unsubscribe", Device, "Remove an FCM device token."),
    route("POST", "/api/v1/push/seal-key", Device, "Register or rotate the device E2EE push seal key."),
    route("POST", "/api/v1/push/preferences", Device, "Update push preferences."),
    route("POST", "/api/push/apns", Device, "Legacy alias of /api/v1/push/apns."),
    route("POST", "/api/push/apns/unsubscribe", Device, "Legacy alias of /api/v1/push/apns/unsubscribe."),
    route("POST", "/api/push/preferences", Device, "Legacy alias of /api/v1/push/preferences."),
    // Mail, voice, diagnostics
    route("POST", "/api/v1/mail/call", Device, "Run one mail RPC method (mail owner only)."),
    route("GET", "/api/v1/mail/status", Device, "Mail service status (mail owner only)."),
    route("GET", "/api/v1/mail/events", Ticket, "WebSocket: mail event stream (mail owner only)."),
    route("PUT", "/api/v1/mail/watcher", Device, "Watch a mail account for the calling phone (mail owner only)."),
    route("DELETE", "/api/v1/mail/watcher/{handle}", Device, "Stop watching for the calling phone (mail owner only)."),
    route("GET", "/api/v1/mail/attachments/download", Device, "Download a cached mail attachment (mail owner only)."),
    route("GET", "/api/v1/voice/status", Device, "Whether this computer can speak, and the recording shape it wants."),
    route("POST", "/api/v1/voice/transcribe", Device, "Transcribe one WAV recording."),
    route("POST", "/api/v1/voice/speak", Device, "Synthesize speech as WAV."),
    route("GET", "/api/v1/voice/live/capabilities", Device, "Available Live Voice V2 realtime providers, voices, and settings."),
    route("POST", "/api/v1/voice/live/sessions", Device, "Start a Live Voice V2 session (OpenAI Realtime, Gemini Live, or Codex Realtime)."),
    route("GET", "/api/v1/voice/live/{sessionId}", Device, "WebSocket: bidirectional Live Voice V2 PCM16 audio and control events."),
    route("POST", "/api/v1/voice/live/{sessionId}/stop", Device, "Stop an active Live Voice V2 session."),
    route("POST", crate::remote::device_logs::DEVICE_LOGS_PATH, Device, "Store the caller's own diagnostic events."),
];

/// Mounted only in builds with the `remote-desktop` feature.
#[cfg(feature = "remote-desktop")]
#[rustfmt::skip]
const REMOTE_DESKTOP_ROUTES: &[RouteEntry] = &[
    route("POST", crate::remote::remote_desktop::PAIR_ROUTE, Device, "Pair for remote desktop (machine Control devices)."),
    route("GET", crate::remote::remote_desktop::STREAM_ROUTE, Device, "WebSocket: remote desktop stream (machine Control devices)."),
    route("POST", crate::remote::remote_desktop::AGENT_ROUTE, Device, "Run one remote desktop agent operation (machine Control devices)."),
    route("POST", crate::remote::remote_desktop::HANDOFF_RESOLVE_ROUTE, Device, "Resolve a pending remote desktop human handoff (machine Control devices)."),
    route("POST", crate::remote::remote_desktop::SHARE_ISSUE_ROUTE, Device, "Issue a time-limited remote desktop share (machine Control devices)."),
    route("POST", crate::remote::remote_desktop::SHARE_REDEEM_ROUTE, Device, "Redeem a share's one-time ticket (account devices, through the relay)."),
    route("POST", crate::remote::remote_desktop::SHARE_LIST_ROUTE, Device, "List the live remote desktop shares (machine Control devices)."),
    route("POST", crate::remote::remote_desktop::SHARE_REVOKE_ROUTE, Device, "End a remote desktop share and its connections (machine Control devices)."),
];
#[cfg(not(feature = "remote-desktop"))]
const REMOTE_DESKTOP_ROUTES: &[RouteEntry] = &[];

/// Every route this build's gateway mounts.
pub fn routes() -> impl Iterator<Item = &'static RouteEntry> {
    ROUTES.iter().chain(REMOTE_DESKTOP_ROUTES)
}

#[derive(Serialize)]
struct ApiHelp {
    version: u32,
    routes: Vec<&'static RouteEntry>,
}

/// `GET /llms.txt`.
pub async fn llms_txt() -> Response {
    (
        [(header::CONTENT_TYPE, "text/markdown; charset=utf-8")],
        LLMS_TXT,
    )
        .into_response()
}

/// `GET /api/help`.
pub async fn api_help() -> Response {
    Json(ApiHelp {
        version: GATEWAY_API_VERSION,
        routes: routes().collect(),
    })
    .into_response()
}
