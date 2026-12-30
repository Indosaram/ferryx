//! Refusal codes of a role pane spawn (supervisor, channel and job panes): the daemon refuses
//! with them and the hub reads them.

/// The spawn would resume a conversation on a computer that may not run the supervisor now.
pub const ROLE_PANE_STANDBY: &str = "ROLE_PANE_STANDBY";
/// A process of an earlier pane of the conversation may still run. Transient.
pub const ROLE_PANE_SURVIVOR: &str = "ROLE_PANE_SURVIVOR";
/// Another spawn is resuming the conversation right now. Transient.
pub const ROLE_PANE_CLAIMED: &str = "ROLE_PANE_CLAIMED";
/// Only the hub resumes a role pane.
pub const ROLE_PANE_HUB_ONLY: &str = "ROLE_PANE_HUB_ONLY";
/// The conversation's agent exited by itself: it resumes after the backoff. Transient.
pub const ROLE_PANE_BACKOFF: &str = "ROLE_PANE_BACKOFF";
/// The conversation's pane ended for a reason the daemon could not read, and was resumed once
/// already since its last completed turn.
pub const ROLE_PANE_UNKNOWN_EXIT: &str = "ROLE_PANE_UNKNOWN_EXIT";

/// A worktree cannot be deleted while the supervisor's work runs in it. Its panes are in no
/// listing a person reads, so the refusal says so instead of naming terminals he cannot find.
pub const WORKTREE_SUPERVISOR_WORK: &str = "WORKTREE_SUPERVISOR_WORK";

/// The conversation is to resume later, so a new one must not be started in its place now: an
/// earlier pane may still run it, another spawn resumes it, or its backoff runs.
pub fn resume_later(code: &str) -> bool {
    matches!(
        code,
        ROLE_PANE_SURVIVOR | ROLE_PANE_CLAIMED | ROLE_PANE_BACKOFF
    )
}
