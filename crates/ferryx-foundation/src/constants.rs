//! Shared leaf constants and host-id helpers across Ferryx crates.

/// Exit code of `remote ssh-grant` when no daemon runs on this machine. The SSH client starts
/// the daemon on this code alone; every other failure exits 1.
pub const SSH_GRANT_EXIT_NO_DAEMON: i32 = 3;

/// Exit code of `remote ssh-grant` when the grant failed and the running daemon is older than
/// this CLI.
pub const SSH_GRANT_EXIT_DAEMON_OUTDATED: i32 = 4;

/// The code for a host token that more than one paired host answers to.
pub const AMBIGUOUS_HOST: &str = "AMBIGUOUS_HOST";

/// The CLI word that selects agent hook reporting: `ferryx agent-hook <agent> <event>`.
pub const AGENT_HOOK_SUBCOMMAND: &str = "agent-hook";

/// Set to `off` in an SSH pane opened while the agent integration is off on this computer: the hook
/// on the target cannot read this computer's setting file.
pub const AGENT_INTEGRATION_ENV: &str = "FERRYX_AGENT_INTEGRATION";

/// The hook-style agents Ferryx's bridge reports for, each with the hook events Ferryx installs.
///
/// Event names are the ones measured in `.omo-parity/facts/`: claude and codex in `local-1.md`,
/// grok in `remote-grok.md` section 5, cline in `local-3.md`, antigravity in `local-2.md`,
/// crush in `remote-crush.md` section 4a and cursor in `cursor-hooks-live-2026-10-23.md`.
/// Claude's `Notification` is left out on purpose: its
/// `permission_prompt` copy arrives about five seconds after `PermissionRequest`, so an approval
/// given in between would be re-blocked by the late copy. Codex never fired `Notification`.
pub const HOOK_AGENTS: [(&str, &[&str]); 7] = [
    (
        "claude",
        &[
            "SessionStart",
            "UserPromptSubmit",
            "PreToolUse",
            "PostToolUse",
            "PermissionRequest",
            "Stop",
            "StopFailure",
            "SessionEnd",
        ],
    ),
    (
        "codex",
        &[
            "SessionStart",
            "UserPromptSubmit",
            "PreToolUse",
            "PostToolUse",
            "PermissionRequest",
            "Stop",
            "SessionEnd",
        ],
    ),
    // Grok has no permission event: the approval screen is announced by `Notification` with
    // `notificationType == "permission_prompt"`, which `payload_reports` keys on.
    (
        "grok",
        &[
            "SessionStart",
            "UserPromptSubmit",
            "PreToolUse",
            "PostToolUse",
            "Notification",
            "Stop",
            "StopFailure",
            "StopCancelled",
            "SessionEnd",
        ],
    ),
    // Cline fires `TaskStart` per turn at prompt submit, and `TaskResume` in its place on the
    // first turn after `--id`. Its `PreToolUse` runs before the approval prompt, so cline has no
    // blocked edge either (local-3.md); that stays with screen inference.
    (
        "cline",
        &[
            "TaskStart",
            "TaskResume",
            "PreToolUse",
            "PostToolUse",
            "TaskComplete",
            "TaskError",
        ],
    ),
    // Only these three were observed firing in the live agy probe (local-2.md). `PostInvocation`
    // is a real event name but never fired, and the tool events need a tool run, so neither is
    // installed until one is measured.
    ("antigravity", &["SessionStart", "PreInvocation", "Stop"]),
    // Crush's only hook event (`internal/hooks/hooks.go:14-16`). It is the working edge and the
    // provider-session capture; idle and blocked stay with screen inference.
    ("crush", &["PreToolUse"]),
    // cursor-agent fired these, in this order, in a logged-in turn (cursor-hooks-live-2026-10-23.md).
    // `afterAgentThought` fires between them and carries no state change, and `sessionEnd` never
    // fired. There is no approval event: the "Run this command?" card sits between `preToolUse`
    // and `beforeShellExecution`, so blocked stays with the screen rule
    // `run_command_card_blocked` (manifests/cursor.toml), as for cline.
    (
        "cursor",
        &[
            "sessionStart",
            "beforeSubmitPrompt",
            "preToolUse",
            "postToolUse",
            "beforeShellExecution",
            "afterShellExecution",
            "stop",
        ],
    ),
];

/// Environment override for the owning host id reported on reference-chat file receipts.
pub const REFERENCE_HOST_ID_ENV: &str = "FERRYX_HOST_ID";

/// Host id used when the host did not name itself.
pub const REFERENCE_LOCAL_HOST_ID: &str = "local";

/// The owning host's id, as reference-chat receipts report it.
pub fn reference_host_id() -> String {
    std::env::var(REFERENCE_HOST_ID_ENV)
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| REFERENCE_LOCAL_HOST_ID.to_string())
}
