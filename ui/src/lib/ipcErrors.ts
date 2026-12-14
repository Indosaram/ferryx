import type { StructuredIpcError } from "./types";

export function worktreeErrorMessage(error: StructuredIpcError) {
  switch (error.code) {
    case "DIRTY_WORKTREE":
      return "The worktree has uncommitted changes. Commit or clean them before this operation.";
    case "WRITER_ALREADY_ACTIVE":
      return "The worktree is currently owned by another writer session.";
    case "GIT_ERROR":
      return "The selected base ref is not allowed or does not exist.";
    default:
      return error.message;
  }
}

/**
 * What to tell the person about a supervisor refusal, by its code. A standby desktop gets the
 * holder's code but never its prose (the paired-host projection drops remote text), so every
 * code that reaches it has its own sentence here; any other code keeps the backend's message.
 */
export function supervisorErrorMessage(error: StructuredIpcError) {
  switch (error.code) {
    case "SUPERVISOR_STANDBY": {
      const holder = error.details?.holderLabel;
      return typeof holder === "string" && holder.trim() !== ""
        ? `The supervisor now runs on ${holder}. Try again.`
        : "The supervisor now runs on another computer. Try again.";
    }
    case "STALE_SUPERVISOR_FENCE":
      return "The supervisor moved to another computer while this was sent. Try again.";
    case "SUPERVISOR_OWNED":
      return "The supervisor already runs this session.";
    case "SUPERVISOR_INSTRUCTION_REQUIRED":
      return "Say what the supervisor should do with this session.";
    case "SUPERVISOR_CHECK_INVALID":
      return "The supervisor couldn't read that check. Rewrite it and try again.";
    case "SUPERVISOR_SESSION_UNKNOWN":
      return "The supervisor doesn't see this session yet. Wait a moment and try again.";
    case "SUPERVISOR_SESSION_NOT_OWNED":
      return "The supervisor isn't running this session.";
    case "SUPERVISOR_PROJECT_UNKNOWN":
      return "This session's folder isn't part of any supervisor project. Add the project to the supervisor first.";
    case "SUPERVISOR_IDENTITY_MISSING":
      return "The supervisor isn't set up yet. Finish setup, then try again.";
    case "SUPERVISOR_GOAL_LIVE":
      return "This session already has a goal the supervisor is working on.";
    case "SUPERVISOR_FLEET_UNAVAILABLE":
    case "SUPERVISOR_SESSIONS_UNAVAILABLE":
      return "The supervisor couldn't read your sessions right now. Try again in a moment.";
    case "REMOTE_HOST_UNMAPPED":
      return "The supervisor's computer isn't paired with the computer this session runs on.";
    case "INVALID_STATE":
      return "The supervisor can't do that in its current state.";
    default:
      return error.message;
  }
}
