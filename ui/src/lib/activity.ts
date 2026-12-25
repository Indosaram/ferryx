import { groupOf, type SessionAttention } from "./supervisorPanel/sessionAttention";
import type { AgentBlockedKind, AgentOutcome, AgentState } from "./types";

export type TerminalActivityState = "working" | "waiting" | "done";

export type TerminalActivity = {
  state: TerminalActivityState;
  title: string;
  isAgent: boolean;
  lastAction?: string;
  summaryText?: string;
  summaryUpdatedAtMs?: number;
  draftHeld?: boolean;
  agentType?: string;
  source?: "screen" | "title";
  /** How the agent identity was established: screen detection vs title parsing. */
  agentSource?: "screen" | "title";
  /**
   * The user has already seen this completion, so it must not light an attention dot.
   *
   * A `done` state is a request for attention, not a durable property of the session. It is set
   * when the completion happens on a visible tab and when the user activates the tab, and it is
   * dropped again by the next `working`/`waiting` turn. The activity entry itself survives so the
   * tab keeps its agent brand icon.
   */
  seen?: boolean;
  /** This attention episode came from automatic restoration, not new agent work. */
  notificationSuppressed?: boolean;
  /**
   * What the agent is blocked on, when the producer can name it.
   *
   * Only the agent's own state report carries this: screen rules and title parsing infer a state
   * word without ever seeing the question, so a `waiting` entry from those paths has no detail.
   */
  detail?: string;
  /** How the program said its turn ended; kept only on a `done` entry. */
  outcome?: AgentOutcome;
  failed?: boolean;
  episodeId?: string | null;
  completedAtMs?: number | null;
  lastSeenAtMs?: number | null;
  episodeAtMs?: number;
  /** What a `waiting` entry needs from the user, when the program said so. */
  kind?: AgentBlockedKind;
  /**
   * The daemon's attention judgment for this pane's session, overlaid by the store from the
   * supervisor panel feed. `groupOf` fuses it with live local terminal evidence.
   */
  attention?: SessionAttention;
};

export type ActivitySummary = {
  workingCount: number;
  waitingCount: number;
  doneCount: number;
  /** Optional for legacy producers; summary functions always populate these fields. */
  failedCount?: number;
  hasFailed?: boolean;
  runningCount: number;
  hasWorking: boolean;
  hasWaiting: boolean;
  hasDone: boolean;
  hasUnread: boolean;
  agentType?: string;
  /** The outcome of the unseen completions (`error` wins over `done`); absent when none reported one. */
  outcome?: AgentOutcome;
  /** Live paired sessions whose host can't be reached; counted nowhere else. Absent when none. */
  hasStale?: boolean;
};

export type ActivityIndicatorState = TerminalActivityState | "failed" | "unread" | null;

function stateRank(state: TerminalActivityState): number {
  if (state === "waiting") return 3;
  if (state === "working") return 2;
  if (state === "done") return 1;
  return 0;
}

function mergeOutcome(current: AgentOutcome | undefined, next: AgentOutcome | undefined): AgentOutcome | undefined {
  return current === "error" || next === "error" ? "error" : (current ?? next);
}

export function summarizeActivities(
  activities: Iterable<TerminalActivity>,
  hasUnread = false,
): ActivitySummary {
  let workingCount = 0;
  let waitingCount = 0;
  let doneCount = 0;
  let bestRank = 0;
  let failedCount = 0;
  let hasStale = false;
  let agentType: string | undefined = undefined;
  let outcome: AgentOutcome | undefined = undefined;

  for (const activity of activities) {
    const group = groupOf(activity);
    // Live work on an unreachable paired host is drawn as stale, never counted as running or waiting.
    if (activity.attention?.stale && (group === "working" || group === "needsYou")) {
      hasStale = true;
      continue;
    }
    const failed = group !== "seen" && (activity.failed === true || activity.attention?.failed === true
      || (group === "needsYou" && (activity.outcome === "error" || activity.attention?.outcome === "error")));
    if (failed) {
      failedCount += 1;
      outcome = mergeOutcome(outcome, "error");
    }
    if (group === "working") workingCount += 1;
    else if (group === "needsYou" && (!failed || activity.kind !== undefined)) waitingCount += 1;
    else if (group === "unread") {
      doneCount += 1;
      outcome = mergeOutcome(outcome, activity.outcome);
    }

    if (activity.agentType !== undefined) {
      const rank = stateRank(activity.state);
      if (rank > bestRank) {
        bestRank = rank;
        agentType = activity.agentType;
      }
    }
  }

  return {
    workingCount,
    waitingCount,
    doneCount,
    runningCount: workingCount,
    hasWorking: workingCount > 0,
    hasWaiting: waitingCount > 0,
    hasDone: doneCount > 0,
    hasUnread,
    failedCount,
    hasFailed: failedCount > 0,
    agentType,
    ...(outcome ? { outcome } : {}),
    ...(hasStale ? { hasStale } : {}),
  };
}

function summaryRank(summary: ActivitySummary): number {
  if (summary.hasWaiting) return 3;
  if (summary.hasWorking) return 2;
  if (summary.hasDone) return 1;
  return 0;
}

export function combineActivitySummaries(
  summaries: Iterable<ActivitySummary>,
  hasUnread = false,
): ActivitySummary {
  let workingCount = 0;
  let waitingCount = 0;
  let doneCount = 0;
  let unread = hasUnread;
  let failedCount = 0;
  let hasFailed = false;
  let hasStale = false;
  let bestRank = 0;
  let agentType: string | undefined = undefined;
  let outcome: AgentOutcome | undefined = undefined;

  for (const summary of summaries) {
    workingCount += summary.workingCount;
    waitingCount += summary.waitingCount;
    doneCount += summary.doneCount;
    failedCount += summary.failedCount ?? 0;
    hasFailed ||= Boolean(summary.hasFailed) || (summary.failedCount ?? 0) > 0;
    unread ||= summary.hasUnread;
    hasStale ||= Boolean(summary.hasStale);
    outcome = mergeOutcome(outcome, summary.outcome);

    if (summary.agentType !== undefined) {
      const rank = summaryRank(summary);
      if (rank > bestRank) {
        bestRank = rank;
        agentType = summary.agentType;
      }
    }
  }

  return {
    workingCount,
    waitingCount,
    doneCount,
    runningCount: workingCount,
    hasWorking: workingCount > 0,
    hasWaiting: waitingCount > 0,
    hasDone: doneCount > 0,
    hasUnread: unread,
    failedCount,
    hasFailed,
    agentType,
    ...(outcome ? { outcome } : {}),
    ...(hasStale ? { hasStale } : {}),
  };
}

/**
 * Needs input > live work > failure > unseen completion > bell. Completion counts remain
 * available to Inbox/badges even while the row shows another session's live work.
 */
export function resolveActivityIndicator(summary: ActivitySummary | undefined): ActivityIndicatorState {
  if (!summary) return null;
  if (summary.hasWaiting) return "waiting";
  if (summary.hasWorking) return "working";
  if (summary.hasFailed || (summary.failedCount ?? 0) > 0) return "failed";
  if (summary.hasDone) return "done";
  if (summary.hasUnread) return "unread";
  return null;
}

export function activityStateToAgentState(state: TerminalActivityState): AgentState {
  if (state === "done") return "exited";
  return state;
}
