import { appLanguage } from "../mail/app/i18n/language";
import { isSupervisorConnectionFailure, reconnectingText } from "./supervisorConnection";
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
      return "Couldn't complete that worktree action. Try again.";
  }
}

/**
 * What to tell the person about a supervisor refusal, by its code. Every supervisor wire code
 * (including the `MHC_*` and `MEMORY_*` families) has its own sentence.
 * Codes that only say the supervisor is out of touch or moving all read "Reconnecting…".
 * Unknown codes fall back to a generic sentence and never return raw `error.message`.
 */
export function supervisorErrorMessage(error: StructuredIpcError): string {
  if (isSupervisorConnectionFailure(error)) return reconnectingText();
  const korean = appLanguage() === "ko";
  if (korean) {
    const said = SUPERVISOR_ERRORS_KO[error.code] ?? familySentenceKo(error.code);
    if (said) return said;
  }
  return supervisorSentence(error) ?? (korean ? SUPERVISOR_ERROR_KO_FALLBACK : SUPERVISOR_ERROR_EN_FALLBACK);
}

/**
 * The Korean sentences, by code. A code missing here keeps its English sentence; one with none
 * (a code this file does not know) reads `SUPERVISOR_ERROR_KO_FALLBACK`.
 */
const SUPERVISOR_ERRORS_KO: Readonly<Record<string, string>> = {
  MHC_QUOTA: "수퍼바이저 에이전트의 사용량이 지금은 소진되었습니다. 나중에 다시 시도하세요.",
  MHC_BUDGET: "수퍼바이저 에이전트의 사용량이 지금은 소진되었습니다. 나중에 다시 시도하세요.",
  MHC_AUTH: "수퍼바이저 컴퓨터에서 수퍼바이저 에이전트가 로그인되어 있지 않습니다.",
  MHC_MISSING_EXECUTABLE: "수퍼바이저 컴퓨터에 수퍼바이저 에이전트가 설치되어 있지 않습니다.",
  MEMORY_REFUSED: "수퍼바이저 메모리가 그 변경을 거부했습니다.",
  MEMORY_CONTENT_RETAINED: "그 메모리의 모든 사본을 지우지 못했습니다. 수퍼바이저는 더 이상 쓰지 않습니다.",
  TURN_IN_FLIGHT: "수퍼바이저가 작업 중입니다. 끝난 뒤 다시 시도하세요.",
  INVENTORY_INCOMPLETE: "수퍼바이저가 아직 모든 세션을 보지 못했습니다. 잠시 후 다시 시도하세요.",
  JUDGE_UNAVAILABLE: "수퍼바이저가 아직 그 실행을 평가하지 못했습니다. 완료로 표시하지 않았습니다.",
  TURN_LIMIT: "그 목표는 턴을 모두 썼습니다. 승인해도 늘어나지 않습니다.",
  SCOPE_NEEDS_OWNER: "그 목표는 수퍼바이저가 혼자 할 수 있는 범위를 넘습니다. 먼저 범위를 승인하세요.",
  GOAL_CLOSED: "그 목표는 이미 끝났습니다.",
  NO_LIVE_RUN: "그 목표는 지금 실행 중인 것이 없습니다.",
  REVISION_CONFLICT: "보내는 동안 목표가 바뀌었습니다. 새로 고친 뒤 다시 시도하세요.",
  STALE_GENERATION: "보내는 동안 목표가 다시 시작되었습니다. 새로 고친 뒤 다시 시도하세요.",
  REQUEST_CONFLICT: "이미 다른 방식으로 결정되었습니다. 새로 고쳐 현재 상태를 확인하세요.",
  INVALID_STATE: "수퍼바이저가 지금 상태에서는 그 작업을 할 수 없습니다.",
  CROSS_OWNER: "다른 소유자의 항목입니다.",
};

const SUPERVISOR_ERROR_EN_FALLBACK = "The supervisor couldn't complete that request. Try again in a moment.";
const SUPERVISOR_ERROR_KO_FALLBACK = "수퍼바이저가 요청을 처리하지 못했습니다. 잠시 후 다시 시도하세요.";

function familySentenceKo(code: string): string | null {
  if (code.startsWith("MHC_")) return "수퍼바이저 에이전트가 지금은 받을 수 없습니다. 잠시 후 다시 시도하세요.";
  if (code.startsWith("MEMORY_")) return "수퍼바이저 메모리가 지금은 받을 수 없습니다. 잠시 후 다시 시도하세요.";
  return null;
}

/** The English sentence for a supervisor code, or null for a code that keeps its own message. */
function supervisorSentence(error: StructuredIpcError): string | null {
  switch (error.code) {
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
    case "UNAUTHORIZED":
      return "You were signed out. Sign in again to continue.";
    case "FORBIDDEN":
    case "PERMISSION_DENIED":
      return "You don't have permission to do that.";
    case "NOT_FOUND":
      return "That item could not be found.";
    case "INVALID_REQUEST":
    case "INVALID_ARGUMENT":
      return "That value can't be used. Check it and try again.";
    case "RATE_LIMITED":
      return "Too many attempts. Wait a minute and try again.";
    case "PLAN_LIMIT":
      return "Your plan's limit has been reached.";
    case "UNSUPPORTED":
      return "That computer's Ferryx version doesn't support this yet. Update Ferryx on that computer.";
    default:
      if (error.code.startsWith("MHC_")) {
        return "The supervisor's agent couldn't take that right now. Try again in a moment.";
      }
      if (error.code.startsWith("MEMORY_")) {
        return "The supervisor's memory couldn't take that right now. Try again in a moment.";
      }
      return null;
  }
}
