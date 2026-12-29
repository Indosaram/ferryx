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
 * supervisor wire code the holder can refuse with (the non-500 codes of the hub's
 * `status_for_code`, including the `MHC_*` and `MEMORY_*` families, plus
 * `STALE_SUPERVISOR_FENCE`) has its own sentence here. Three are left to `HolderBanner`'s
 * `holderFailureText`, which the panel shows for any refused write that names an out-of-reach
 * holder: `SUPERVISOR_UNAVAILABLE`, `SUPERVISOR_HOLDER_OUTDATED` and
 * `SUPERVISOR_HOLDER_REPAIR_REQUIRED`. The generic machine codes the hub shares with every
 * other caller (`INVALID_REQUEST`, `UNAUTHORIZED`, `FORBIDDEN`, `NOT_FOUND`) keep the backend's
 * message, because a local refusal's message under them is the only reason given; so does every
 * non-supervisor code (transport, paired host).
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
    case "WAIT_CYCLE":
      return "A goal can't wait on itself or on a goal that waits on it.";
    case "CROSS_OWNER":
      return "That belongs to a different owner.";
    case "LEGACY_DONE_CHECK_INVALID":
      return "That lane has no done check the supervisor can run. Give it requirements of your own to adopt it.";
    case "HOLD_UNCONFIRMED":
      return "The supervisor couldn't confirm the hold. Nothing changed; try again.";
    case "REVISION_CONFLICT":
      return "The goal changed while this was sent. Refresh and try again.";
    case "NO_LIVE_RUN":
      return "That goal has nothing running right now.";
    case "DISPATCH_IN_FLIGHT":
      return "The supervisor is already sending work for this goal. Wait for it to land.";
    case "SUPERSEDED":
      return "That work was withdrawn before it was sent.";
    case "REQUEST_CONFLICT":
      return "This was already decided another way. Refresh to see the current state.";
    case "ILLEGAL_TRANSITION":
      return "That goal can't move to that state from where it is now.";
    case "GOAL_CLOSED":
      return "That goal has already ended.";
    case "STALE_GENERATION":
      return "The goal restarted while this was sent. Refresh and try again.";
    case "DISPATCH_PENDING":
      return "This goal already has work waiting to be sent.";
    case "NOT_CLAIMABLE":
      return "That work can no longer be picked up.";
    case "RECEIPT_OUT_OF_ORDER":
      return "The supervisor got that update out of order and ignored it.";
    case "RUN_MISMATCH":
      return "That update belongs to an earlier run of the goal.";
    case "SESSION_MISMATCH":
      return "That update came from a different session than the goal's.";
    case "TURN_IN_FLIGHT":
      return "The supervisor is in the middle of a turn. Try again when it finishes.";
    case "NOTHING_TO_RELEASE":
      return "That goal has nothing to do next, so there's nothing to approve.";
    case "SETUP_CONFLICT":
      return "That setup would change what the supervisor already holds (its owner, a project name or a project's computer).";
    case "SCOPE_NEEDS_OWNER":
      return "That goal reaches beyond what the supervisor may do alone. Approve its scope first.";
    case "LEGACY_LANE_LIVE":
      return "That lane still has work running. Stop it before the supervisor adopts it.";
    case "LEGACY_TERMS_CHANGED":
      return "That lane's goal changed while it was being adopted. Adopt it again.";
    case "LEGACY_GOAL_OFF":
      return "That lane's goal loop is off, so there's nothing for the supervisor to adopt.";
    case "TURN_LIMIT":
      return "That goal has used all its turns. An approval doesn't add more.";
    case "JUDGE_UNAVAILABLE":
      return "The supervisor couldn't grade that run yet. It isn't marked done.";
    case "INVENTORY_INCOMPLETE":
      return "The supervisor couldn't see every session yet. Try again in a moment.";
    case "MEMORY_UNAVAILABLE":
      return "The supervisor's memory isn't reachable right now. Try again in a moment.";
    case "MEMORY_CONTENT_RETAINED":
      return "The supervisor couldn't remove every copy of that memory. It will stop using it.";
    case "MEMORY_REFUSED":
      return "The supervisor's memory refused that change.";
    case "MHC_QUOTA":
    case "MHC_BUDGET":
      return "The supervisor's agent is out of quota for now. Try again later.";
    case "MHC_AUTH":
      return "The supervisor's agent isn't signed in on the supervisor's computer.";
    case "MHC_MISSING_EXECUTABLE":
      return "The supervisor's agent isn't installed on the supervisor's computer.";
    case "MHC_NOT_RUNNING":
      return "The supervisor is restarting. Send it again in a moment.";
    default:
      if (error.code.startsWith("MHC_")) {
        return "The supervisor's agent couldn't take that right now. Try again in a moment.";
      }
      if (error.code.startsWith("MEMORY_")) {
        return "The supervisor's memory couldn't take that right now. Try again in a moment.";
      }
      return error.message;
  }
}
