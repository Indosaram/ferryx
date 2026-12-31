// Pure view model for the supervisor panel (plan D5/D9/D11/D12).
// `applyPanelEvent` folds owner event frames into a PanelSnapshot and
// `buildPanelView` derives the sections the panel renders. No I/O, no clocks:
// callers pass `nowMs`.
import { backendSessionIdOf, effectiveAttentionGroup, groupOf, hostIdOf, isDemandLive, type AttentionGroup } from "./sessionAttention";
import {
  failedDeliveryState,
  isOutcomeUnknownCode,
  OPERATION_OUTCOME_UNKNOWN,
  parseCanonicalDeliveryState,
  unknownDeliveryState,
} from "../canonicalOutcome";
import type { CanonicalDeliveryState, InboxAnswerPayload, TriageState } from "../scopedContracts";
import type { HoldItem, RankBand } from "./holdOrder";
import { elapsedLabel } from "./timeFormat";
import { isQueueReason, queueReasonPill } from "../queueReasons";
import { localized, appLanguage, type MailLanguage } from "../../mail/app/i18n/language";
import type {
  ActionEntry,
  ActionKind,
  Escalation,
  EvidenceRef,
  FleetSession,
  PanelEvent,
  PanelSnapshot,
  PendingPrompt,
  PromptOrigin,
  RuleKind,
  SessionHealth,
  SessionRef,
  StandingRule,
  UndoHandle,
} from "./contract";

const DEFAULT_STALL_THRESHOLD_SECS = 300;
const LOG_COLLAPSED_COUNT = 2;

/**
 * D12 glyphs a session row can carry, drawn from the session's attention group (`groupOf`).
 * `failed` is a needs-you row whose health says the agent died: a fresh `failed` health
 * observation passed in `PanelViewOptions.health`, or the session's own `health`.
 */
export type SessionGlyph = "needsYou" | "failed" | "unread" | "working" | "idle";

export interface DecisionOptionView {
  /** Index into the prompt's original `options` (what the answer route takes). */
  index: number;
  label: string;
  recommended: boolean;
}

export interface DecisionView {
  sessionRef: SessionRef;
  sessionTitle: string;
  hostLabel: string | null;
  promptId: string;
  screenRevision: string | null;
  question: string;
  command: string | null;
  /** The option a typed answer goes to, when the prompt takes one. */
  customOptionIndex?: number;
  reason: string;
  /** Recommended option first, the rest in their original order. */
  options: DecisionOptionView[];
  createdAtMs: number;
  /** Where the prompt came from; absent for a plain screen prompt from an older hub. */
  origin?: PromptOrigin;
  /** The prompt stops the session until answered. */
  blocking?: boolean;
}

/** An escalation dropped from `decisions` because it breaks the contract. */
export interface RejectedEscalation {
  sessionRef: SessionRef;
  reason: string;
}

export interface ActionView {
  id: number;
  sessionRef: SessionRef | null;
  kind: ActionKind;
  summary: string;
  basis: string;
  /** D9: a supervisor claim with no evidence renders the grey "Unverified" chip. */
  unverified: boolean;
  undoable: boolean;
  live: boolean;
  createdAtMs: number;
}

export interface SessionRowView {
  sessionRef: SessionRef;
  title: string;
  hostLabel: string;
  glyph: SessionGlyph;
  /** Provider-reported Working whose screen has not changed past the stall threshold. */
  stalled: boolean;
  /** "screen unchanged for 7 min" (stalled) / "waiting 23 min" (blocked) / null. */
  age: string | null;
  /** Why the session stopped, in one line (daemon `reason`); null when it has nothing to say. */
  reason: string | null;
  /** One-line why: last assistant line, or "status unknown". */
  why: string;
  stale: boolean;
  /** Blocked with a prompt the hub has not turned into a decision card (yet). */
  judging: boolean;
  /** Waiting or failed with live demand (`isDemandLive`): listed under "Needs you" and counted. */
  waiting: boolean;
  /** Blocked rows are waiting; an inject-now nudge makes sense. */
  injectable: boolean;
  /** ms epoch the session entered its current state (falls back to its last report). */
  changedAtMs: number;
  /** A needs-you row whose prompt or inbox ask stops the session: pinned above other needs-you rows. */
  blocking?: boolean;
  /** The session's attention episode and triage revision, sent back with a triage mark. */
  triage?: { episodeId: string | null; revision: number | null };
  /** ms epoch an active session snooze ends; absent when the session is not snoozed. */
  snoozeUntilMs?: number;
  /** The owner marked the current episode done. */
  settled?: boolean;
  /** The session's last send, in the canonical delivery vocabulary. */
  delivery?: DeliveryPillView;
  /** A send held because the owner's draft is in the pane. */
  heldDraft?: HeldDraftView;
}

/** Why a session cannot go on without the owner, worst first. */
export type BlockerKind = "failed" | "decision" | "waiting" | "stalled";

/** One line of the "what is stuck on what" summary at the top of the panel. */
export interface BlockerLine {
  sessionRef: SessionRef;
  title: string;
  kind: BlockerKind;
  /** What it is stuck on, in one line: the question, the stop reason, or how long it has been silent. */
  text: string;
}

export interface LogView {
  /** Newest first, collapsed to the last two. */
  visible: ActionView[];
  /** Newest first, every non-live entry ("All N"). */
  all: ActionView[];
  total: number;
}

export interface PanelView {
  statusLine: string;
  headerLine: string;
  runningCount: number;
  handledToday: number;
  /** Sessions waiting on the owner that no decision card covers: the headline may not say "all clear". */
  waitingCount: number;
  paused: boolean;
  setupRequired: boolean;
  decisions: DecisionView[];
  handling: ActionView[];
  /** Sessions read most recent state change first within their glyph rank. */
  sessions: SessionRowView[];
  /** Names the paired computers the supervisor cannot see into; null when there are none. */
  unsupervisedHosts: string | null;
  /** Every session that is stuck: failed, a decision, waiting on the owner, then stalled. */
  blockers: BlockerLine[];
  log: LogView;
  rulesLine: string;
  rejected: RejectedEscalation[];
}

export interface PanelViewOptions {
  nowMs: number;
  /** Start of the owner's local day; defaults to local midnight of `nowMs`. */
  startOfDayMs?: number;
  /** Latest health per session, when the caller has it (not part of `PanelSnapshot`). */
  health?: ReadonlyMap<SessionRef, SessionHealth>;
}

// ---------------------------------------------------------------------------
// Reducer

/**
 * Inserts `action` into an already newest-first sorted list without O(L log L) re-sorting.
 * In streaming order (`panel.action`), new entries prepend in O(1) comparison + single copy.
 */
function insertSortedAction(list: readonly ActionEntry[], action: ActionEntry): ActionEntry[] {
  const len = list.length;
  if (len === 0) return [action];
  if (newestFirst(action, list[0]!) <= 0) {
    return [action, ...list];
  }
  if (newestFirst(action, list[len - 1]!) >= 0) {
    return [...list, action];
  }
  let lo = 0;
  let hi = len;
  while (lo < hi) {
    const mid = (lo + hi) >>> 1;
    if (newestFirst(list[mid]!, action) <= 0) lo = mid + 1;
    else hi = mid;
  }
  const next = new Array<ActionEntry>(len + 1);
  for (let i = 0; i < lo; i++) next[i] = list[i]!;
  next[lo] = action;
  for (let i = lo; i < len; i++) next[i + 1] = list[i]!;
  return next;
}

/**
 * Whether `next` may replace `current` (same action id). Older reports never win; at the same
 * instant a completion is terminal, so a repeated live frame cannot reopen a finished action.
 */
function supersedes(next: ActionEntry, current: ActionEntry): boolean {
  if (next.updatedAtMs !== current.updatedAtMs) return next.updatedAtMs > current.updatedAtMs;
  return !(next.live && !current.live);
}

function replaceOrAppend<T>(list: T[], match: (item: T) => boolean, next: T): T[] {
  const index = list.findIndex(match);
  if (index < 0) return [...list, next];
  const copy = list.slice();
  copy[index] = next;
  return copy;
}

/**
 * The one reducer for owner `panel.*` frames, used by the desktop host and the phone alike.
 *
 * - `panel.action`: upsert by action `id`. A live frame lives in `handling`, a finished one in
 *   `log` (newest first); the other list drops it, so an action is never in both. A frame older
 *   than the stored one (`updatedAtMs`) is ignored, so a late live frame cannot resurrect a
 *   completed action; a genuinely newer live frame (the incident came back) reopens it.
 * - `panel.decision`: `null` removes the session's decision; otherwise it replaces it in place
 *   (new ones append). An older prompt never replaces a newer one, and an escalation that breaks
 *   the contract (no usable recommendation, blank reason) is ignored, never shown.
 * - `panel.session`: upsert by ref; an older report never replaces a newer one, an equal one does.
 * - `panel.rules`: replaces the list.
 */
export function applyPanelEvent(
  snapshot: PanelSnapshot,
  event: PanelEvent,
): PanelSnapshot {
  switch (event.type) {
    case "panel.decision": {
      const { decision } = event;
      if (decision === null) {
        return {
          ...snapshot,
          decisions: snapshot.decisions.filter((item) => item.sessionRef !== event.sessionRef),
        };
      }
      if (decision.sessionRef !== event.sessionRef || validateEscalation(decision) !== null) {
        return snapshot;
      }
      const current = snapshot.decisions.find((item) => item.sessionRef === event.sessionRef);
      if (current && decision.createdAtMs < current.createdAtMs) return snapshot;
      return {
        ...snapshot,
        decisions: replaceOrAppend(
          snapshot.decisions,
          (item) => item.sessionRef === event.sessionRef,
          decision,
        ),
      };
    }
    case "panel.action": {
      const { action } = event;
      let supersedesAll = true;
      let inHandling = false;
      let inLog = false;
      for (let i = 0; i < snapshot.handling.length; i++) {
        const entry = snapshot.handling[i]!;
        if (entry.id === action.id) {
          inHandling = true;
          if (!supersedes(action, entry)) {
            supersedesAll = false;
            break;
          }
        }
      }
      if (supersedesAll) {
        for (let i = 0; i < snapshot.log.length; i++) {
          const entry = snapshot.log[i]!;
          if (entry.id === action.id) {
            inLog = true;
            if (!supersedes(action, entry)) {
              supersedesAll = false;
              break;
            }
          }
        }
      }
      if (!supersedesAll) return snapshot;
      const handling = inHandling
        ? snapshot.handling.filter((entry) => entry.id !== action.id)
        : snapshot.handling;
      const log = inLog
        ? snapshot.log.filter((entry) => entry.id !== action.id)
        : snapshot.log;
      return action.live
        ? { ...snapshot, handling: insertSortedAction(handling, action), log }
        : { ...snapshot, handling, log: insertSortedAction(log, action) };
    }
    case "panel.session": {
      const { session } = event;
      const current = snapshot.sessions.find((item) => item.sessionRef === session.sessionRef);
      // The daemon stamps every read uniquely (`observedAt`), so an equal stamp is the held read
      // announced again with what changed around it: `stale`, or who handles it.
      if (current && session.updatedAtMs < current.updatedAtMs) return snapshot;
      return {
        ...snapshot,
        sessions: replaceOrAppend(
          snapshot.sessions,
          (item) => item.sessionRef === session.sessionRef,
          session,
        ),
      };
    }
    case "panel.sessionRemoved":
      return {
        ...snapshot,
        sessions: snapshot.sessions.filter((item) => item.sessionRef !== event.sessionRef),
        decisions: snapshot.decisions.filter((item) => item.sessionRef !== event.sessionRef),
      };
    case "panel.resync":
      return snapshot;
    case "panel.rules":
      return { ...snapshot, rules: event.rules };
    case "panel.prs":
    case "panel.lanes":
      // These have their own stores, outside the fleet panel snapshot.
      return snapshot;
    default:
      // Older/newer peers can send sibling panel frames this build does not know.
      return snapshot;
  }
}

// ---------------------------------------------------------------------------
// Selectors

/**
 * The one "needs you" number every surface shows (headers, tab and rail badges, section
 * counts): decision cards plus waiting or failed sessions no card covers.
 */
export function needsYouCount(view: Pick<PanelView, "decisions" | "waitingCount">): number {
  return view.decisions.length + view.waitingCount;
}

export function formatStatusLine(decisionCount: number, waitingCount = 0, judging = 0): string {
  if (decisionCount > 0) {
    return MODEL_COPY.decisionsForYou(decisionCount);
  }
  // A blocked session the hub has not escalated is still work the owner must do: never report
  // the all-clear while one is on screen, and say plainly when the hub is still deciding.
  if (waitingCount > 0) {
    return MODEL_COPY.lanesWaiting(waitingCount, judging);
  }
  return MODEL_COPY.nothingNeedsYou;
}

const formatMinutes = elapsedLabel;

export function validateEscalation(escalation: Escalation): string | null {
  const index: unknown = escalation.recommendedIndex;
  if (index !== undefined) {
    if (typeof index !== "number" || !Number.isInteger(index)) {
      return "invalid recommendedIndex";
    }
    if (index < 0 || index >= escalation.prompt.options.length) {
      return "recommendedIndex out of range";
    }
  }
  const reason: unknown = escalation.reason;
  if (typeof reason !== "string" || reason.trim() === "") {
    return "missing reason";
  }
  return null;
}

function orderedOptions(
  prompt: PendingPrompt,
  recommendedIndex: number | undefined,
): DecisionOptionView[] {
  const all = prompt.options.map((label, index) => ({
    index,
    label,
    recommended: index === recommendedIndex,
  }));
  return [
    ...all.filter((option) => option.recommended),
    ...all.filter((option) => !option.recommended),
  ];
}

const CLAIM_KINDS: ReadonlySet<ActionKind> = new Set<ActionKind>([
  "answered",
  "retried",
  "resumed",
  "cancelled",
  "stopped",
  "finished",
]);

/**
 * D9: what counts as a delivery event. A ref to a prompt, a session or a goal names what the
 * claim is about, and an answer-history entry explains why an answer was chosen; neither proves
 * anything happened. Only a delivery receipt, a state-transition sequence or a commit does.
 */
export const DELIVERY_EVIDENCE_KINDS: ReadonlySet<string> = new Set([
  "receipt",
  "delivery",
  "stateTransition",
  "commit",
]);

export function hasDeliveryEvidence(evidence: readonly EvidenceRef[]): boolean {
  return evidence.some((ref) => DELIVERY_EVIDENCE_KINDS.has(ref.kind));
}

/** A supervisor chat reply is a claim unless it carries a delivery event or the rule it wrote. */
export function isReplyUnverified(evidence: readonly EvidenceRef[]): boolean {
  return !(hasDeliveryEvidence(evidence) || evidence.some((ref) => ref.kind === "rule"));
}

function actionView(entry: ActionEntry): ActionView {
  return {
    id: entry.id,
    sessionRef: entry.sessionRef,
    kind: entry.kind,
    summary: entry.summary,
    basis: entry.basis,
    unverified: CLAIM_KINDS.has(entry.kind) && !hasDeliveryEvidence(entry.evidence),
    undoable: entry.undo !== null,
    live: entry.live,
    createdAtMs: entry.createdAtMs,
  };
}

function newestFirst(a: ActionEntry, b: ActionEntry): number {
  return b.createdAtMs - a.createdAtMs || b.id - a.id;
}

function latestGlobalRule(
  rules: StandingRule[],
  kind: RuleKind,
): StandingRule | null {
  let found: StandingRule | null = null;
  for (const rule of rules) {
    const { repo, hostId, agent } = rule.scope;
    if (rule.kind !== kind || repo || hostId || agent) continue;
    if (!found || rule.id > found.id) found = rule;
  }
  return found;
}

function stallThresholdMs(rules: StandingRule[]): number {
  const params = latestGlobalRule(rules, "stallRestart")?.params;
  const secs = params?.thresholdSecs;
  return (typeof secs === "number" && secs > 0 ? secs : DEFAULT_STALL_THRESHOLD_SECS) * 1000;
}

const MODEL_COPY = localized({
  en: {
    decisionsForYou: (count: number) =>
      `${count} ${count === 1 ? "decision" : "decisions"} for you. The rest is running.`,
    lanesWaiting: (count: number, judging: number) =>
      `${count} ${count === 1 ? "lane is" : "lanes are"} waiting for you.${judging > 0 ? " The supervisor is still deciding." : ""}`,
    nothingNeedsYou: "Nothing needs you.",
    headerLine: (runningCount: number, handledToday: number) =>
      `${runningCount} running · handled ${handledToday} ${handledToday === 1 ? "thing" : "things"} today`,
    unsupervisedHosts: (hosts: readonly string[]) =>
      `Not supervised: ${hosts.join(", ")}. Pair again with full access to include it.`,
    statusUnknown: "status unknown",
    retryEvery: (every: string) => `retries upstream errors every ${every}`,
    retryBackoff: "retries upstream errors on a backoff",
    restartSilent: (after: string) => `restarts sessions silent for ${after}`,
    resumeQuota: "resumes after usage limits reset",
    askIrreversible: "asks before anything irreversible",
    scopedExtra: (count: number) => ` (+${count} ${count === 1 ? "rule" : "rules"} for specific projects)`,
    noRules: (extra: string) => `No standing rules${extra}.`,
    joinRules: (parts: readonly string[]) => {
      const head = parts.slice(0, -1).join(", ");
      const body = head ? `${head}, and ${parts[parts.length - 1]}` : parts[0];
      return `${body.charAt(0).toUpperCase()}${body.slice(1)}`;
    },
    screenUnchanged: (age: string) => `screen unchanged for ${age}`,
    waiting: (age: string) => `waiting ${age}`,
    deciding: "supervisor deciding",
  },
  ko: {
    decisionsForYou: (count: number) => `확인할 결정이 ${count}건 있습니다. 나머지는 실행 중입니다.`,
    lanesWaiting: (count: number, judging: number) =>
      `작업 ${count}건이 기다리고 있습니다.${judging > 0 ? " 수퍼바이저가 아직 판단 중입니다." : ""}`,
    nothingNeedsYou: "지금 확인할 항목이 없습니다.",
    headerLine: (runningCount: number, handledToday: number) =>
      `${runningCount}개 실행 중 · 오늘 ${handledToday}건 처리`,
    unsupervisedHosts: (hosts: readonly string[]) =>
      `관리되지 않는 컴퓨터: ${hosts.join(", ")}. 포함하려면 전체 권한으로 다시 페어링하세요.`,
    statusUnknown: "상태를 알 수 없음",
    retryEvery: (every: string) => `서버 오류를 ${every}마다 재시도`,
    retryBackoff: "서버 오류를 간격을 늘려 가며 재시도",
    restartSilent: (after: string) => `${after} 동안 응답 없는 세션을 다시 시작`,
    resumeQuota: "사용량 한도가 풀리면 재개",
    askIrreversible: "되돌릴 수 없는 작업 전에 묻기",
    scopedExtra: (count: number) => ` (특정 프로젝트 규칙 +${count}개)`,
    noRules: (extra: string) => `정해 둔 규칙이 없습니다${extra}.`,
    joinRules: (parts: readonly string[]) => parts.join(", "),
    screenUnchanged: (age: string) => `${age} 동안 화면 변화 없음`,
    waiting: (age: string) => `${age}째 대기`,
    deciding: "수퍼바이저 판단 중",
  },
});

export function formatRulesLine(rules: StandingRule[]): string {
  const parts: string[] = [];
  const retry = latestGlobalRule(rules, "upstreamRetry");
  if (retry) {
    // A plain-language rule change ("retry every 5 min") stores one fixed interval; show it, so
    // the owner sees the line change. The default rule keeps its backoff wording.
    const backoff = retry.params.backoffSecs;
    const every = retry.params.thenEverySecs;
    const fixed =
      typeof every === "number" && every > 0 && Array.isArray(backoff) && backoff.every((secs) => secs === every);
    parts.push(fixed ? MODEL_COPY.retryEvery(formatMinutes(every * 1000)) : MODEL_COPY.retryBackoff);
  }
  const stall = latestGlobalRule(rules, "stallRestart");
  if (stall) {
    parts.push(MODEL_COPY.restartSilent(formatMinutes(stallThresholdMs(rules))));
  }
  if (latestGlobalRule(rules, "quotaResume")) {
    parts.push(MODEL_COPY.resumeQuota);
  }
  const ask = latestGlobalRule(rules, "askBeforeIrreversible");
  if (ask && ask.params.enabled !== false) {
    parts.push(MODEL_COPY.askIrreversible);
  }
  const scoped = rules.filter(
    (rule) => rule.scope.repo || rule.scope.hostId || rule.scope.agent,
  ).length;
  const extra = scoped > 0 ? MODEL_COPY.scopedExtra(scoped) : "";
  if (parts.length === 0) return MODEL_COPY.noRules(extra);
  return `${MODEL_COPY.joinRules(parts)}${extra}.`;
}

const GROUP_GLYPH: Record<AttentionGroup, SessionGlyph> = {
  needsYou: "needsYou",
  unread: "unread",
  working: "working",
  seen: "idle",
};

const GLYPH_RANK: Record<SessionGlyph, number> = { needsYou: 0, failed: 1, unread: 2, working: 3, idle: 4 };

/** A failed health report counts only while the session has not changed state since it. */
function hasFailed(session: FleetSession, health: SessionHealth | undefined): boolean {
  // Telemetry on the session itself: the daemon says the agent died mid-turn and no newer state
  // has replaced the report since (a new turn clears it on the daemon).
  if (!session.stale && session.health?.type === "failed" && session.state !== "working") return true;
  return (
    !session.stale &&
    health?.kind.type === "failed" &&
    health.observedAtMs >= (session.stateSinceMs ?? 0)
  );
}

const UNSUPERVISED_REASON: Record<NonNullable<FleetSession["unsupervised"]>, string> = localized({
  en: {
    hostUnreachable: "",
    unknownAgent: "Not supervised: the supervisor does not support this agent",
    noAgentEvents: "Not supervised: the agent has not reported its status",
    promptNotReported: "Not supervised: the agent has not reported this prompt",
  },
  ko: {
    hostUnreachable: "",
    unknownAgent: "관리되지 않음: 수퍼바이저가 이 에이전트를 지원하지 않습니다",
    noAgentEvents: "관리되지 않음: 에이전트가 아직 상태를 보고하지 않았습니다",
    promptNotReported: "관리되지 않음: 에이전트가 이 프롬프트를 보고하지 않았습니다",
  },
});

/** Why the session stopped, and why the supervisor cannot help when it cannot. */
function rowReason(session: FleetSession): string | null {
  const unsupervised = session.unsupervised ? UNSUPERVISED_REASON[session.unsupervised] : null;
  return [session.reason?.trim(), unsupervised].filter(Boolean).join(" \u00b7 ") || null;
}

function sessionRow(
  session: FleetSession,
  nowMs: number,
  stallMs: number,
  health: SessionHealth | undefined,
): SessionRowView {
  const failed = hasFailed(session, health);
  const group = triagedGroup(session, groupOf({ attention: session.attention, state: session.state, failed }), nowMs);
  const glyph = group === "needsYou" && failed ? "failed" : GROUP_GLYPH[group];
  // A prompt the hub holds but has not escalated: the supervisor is judging this lane.
  const judging = session.pendingPrompt !== null && !session.stale;
  const stalled =
    session.state === "working" &&
    session.stateSource === "provider" &&
    session.screenChangedAtMs !== null &&
    nowMs - session.screenChangedAtMs >= stallMs;
  let age: string | null = null;
  if (stalled && session.screenChangedAtMs !== null) {
    age = MODEL_COPY.screenUnchanged(formatMinutes(nowMs - session.screenChangedAtMs));
  } else if (session.state === "blocked" && group === "needsYou") {
    // Only a row that needs the owner says how long it has waited; an acknowledged (seen) or
    // supervisor-handled prompt must not read like one that still needs them.
    const waited =
      session.stateSinceMs !== null ? MODEL_COPY.waiting(formatMinutes(nowMs - session.stateSinceMs)) : null;
    // Plain words, not the hub's term: the supervisor holds this prompt and has not decided yet.
    age = judging ? (waited ? `${MODEL_COPY.deciding} \u00b7 ${waited}` : MODEL_COPY.deciding) : waited;
  }
  return {
    sessionRef: session.sessionRef,
    title: session.title,
    hostLabel: session.hostLabel,
    glyph,
    stalled,
    age,
    reason: rowReason(session),
    why: session.state === "unknown" ? MODEL_COPY.statusUnknown : (session.lastAssistantLine ?? ""),
    stale: session.stale,
    judging,
    waiting: (glyph === "needsYou" || glyph === "failed") && isDemandLive(session, nowMs),
    injectable: session.state === "blocked",
    changedAtMs: session.stateSinceMs ?? session.updatedAtMs,
    ...triageFields(session, group, nowMs),
  };
}

/**
 * A settled or snoozed episode is re-judged here with the daemon's own rule
 * (`effectiveAttentionGroup`), so a snooze that expired since the last frame shows unread again
 * without waiting for one. Only the unread/seen choice is local; every other group is the daemon's.
 */
function triagedGroup(session: FleetSession, group: AttentionGroup, nowMs: number): AttentionGroup {
  const axes = session.attention?.axes;
  if (!axes || (group !== "unread" && group !== "seen")) return group;
  if (session.snoozeUntilMs === undefined && session.settledAtMs === undefined) return group;
  const judged = effectiveAttentionGroup(axes, session.settledAtMs !== undefined, isSnoozed(session, nowMs));
  return judged === "unread" || judged === "seen" ? judged : group;
}

function isSnoozed(session: Pick<FleetSession, "snoozeUntilMs">, nowMs: number): boolean {
  return session.snoozeUntilMs !== undefined && session.snoozeUntilMs > nowMs;
}

function isBlockingPrompt(prompt: PendingPrompt | null): boolean {
  return prompt !== null && (prompt.blocking === true || prompt.origin === "inboxAsk");
}

function triageFields(session: FleetSession, group: AttentionGroup, nowMs: number): Partial<SessionRowView> {
  const fields: Partial<SessionRowView> = {};
  if (group === "needsYou" && isBlockingPrompt(session.pendingPrompt)) fields.blocking = true;
  if (session.episodeId != null || session.triageRevision !== undefined) {
    fields.triage = { episodeId: session.episodeId ?? null, revision: session.triageRevision ?? null };
  }
  if (isSnoozed(session, nowMs)) fields.snoozeUntilMs = session.snoozeUntilMs;
  if (session.settledAtMs !== undefined) fields.settled = true;
  const delivery = sessionDeliveryOf(session);
  if (delivery) fields.delivery = deliveryPill(delivery.state);
  const held = heldDraftOf(session, delivery);
  if (held) fields.heldDraft = held;
  return fields;
}

const BLOCKER_RANK: Record<BlockerKind, number> = { failed: 0, decision: 1, waiting: 2, stalled: 3 };

/**
 * What is stuck and on what, worst first and most recent first within a kind. Sessions with a
 * decision card are stuck on its question; waiting and failed rows on their stop reason; a
 * stalled working row on its silent screen, which is otherwise buried among the running ones.
 */
function blockerLines(decisions: DecisionView[], sessions: SessionRowView[]): BlockerLine[] {
  const atMs = new Map<SessionRef, number>();
  const lines: BlockerLine[] = decisions.map((decision) => {
    atMs.set(decision.sessionRef, decision.createdAtMs);
    return { sessionRef: decision.sessionRef, title: decision.sessionTitle, kind: "decision", text: decision.question };
  });
  for (const row of sessions) {
    const kind: BlockerKind | null =
      row.waiting ? (row.glyph === "failed" ? "failed" : "waiting") : row.stalled ? "stalled" : null;
    if (kind === null) continue;
    const fallback = kind === "failed" ? "the agent stopped" : (row.age ?? "waiting for you");
    atMs.set(row.sessionRef, row.changedAtMs);
    lines.push({
      sessionRef: row.sessionRef,
      title: row.title,
      kind,
      text: kind === "stalled" ? (row.age ?? fallback) : (row.reason ? plainReason(row.reason) : fallback),
    });
  }
  return lines.sort(
    (a, b) =>
      BLOCKER_RANK[a.kind] - BLOCKER_RANK[b.kind] ||
      (atMs.get(b.sessionRef) ?? 0) - (atMs.get(a.sessionRef) ?? 0),
  );
}

const UUID_RE = /\b[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\b/gi;
/** A hex token with at least one digit and one letter: a commit hash or an internal id. */
const HEX_ID_RE = /\b(?=[0-9a-f]*\d)(?=[0-9a-f]*[a-f])[0-9a-f]{4,40}\b/gi;

/**
 * Plan "Must NOT have": no raw ids in default views. A reason is free text from the hub (model
 * output, error strings), so a commit hash or uuid in it is elided rather than shown.
 */
export function plainReason(reason: string): string {
  return reason.replace(UUID_RE, "\u2026").replace(HEX_ID_RE, "\u2026");
}

/** Of several live incidents on one session, the one updated last is what is happening now. */
function moreCurrent(a: ActionEntry, b: ActionEntry): boolean {
  return (a.updatedAtMs - b.updatedAtMs || a.createdAtMs - b.createdAtMs || a.id - b.id) > 0;
}

function localStartOfDay(nowMs: number): number {
  const day = new Date(nowMs);
  day.setHours(0, 0, 0, 0);
  return day.getTime();
}

export function buildPanelView(
  snapshot: PanelSnapshot,
  options: PanelViewOptions,
): PanelView {
  const { nowMs } = options;
  const startOfDayMs = options.startOfDayMs ?? localStartOfDay(nowMs);

  // One FleetSession per ref; the freshest report wins.
  const fleet = new Map<SessionRef, FleetSession>();
  for (const session of snapshot.sessions) {
    const prev = fleet.get(session.sessionRef);
    if (!prev || session.updatedAtMs >= prev.updatedAtMs) {
      fleet.set(session.sessionRef, session);
    }
  }

  const rejected: RejectedEscalation[] = [];
  const decisionByRef = new Map<SessionRef, Escalation>();
  for (const escalation of snapshot.decisions) {
    const problem = validateEscalation(escalation);
    if (problem) {
      rejected.push({ sessionRef: escalation.sessionRef, reason: problem });
      continue;
    }
    // A decision on a stale, departed or working session is not a card and hides nothing.
    const session = fleet.get(escalation.sessionRef);
    if (!isDemandLive(session, nowMs) || groupOf(session) === "working") continue;
    const prev = decisionByRef.get(escalation.sessionRef);
    if (!prev || escalation.createdAtMs >= prev.createdAtMs) {
      decisionByRef.set(escalation.sessionRef, escalation);
    }
  }
  const decisions: DecisionView[] = [...decisionByRef.values()].map((escalation) => {
    const session = fleet.get(escalation.sessionRef)!;
    return {
      sessionRef: escalation.sessionRef,
      sessionTitle: session.title,
      hostLabel: session.hostLabel,
      promptId: escalation.prompt.promptId,
      screenRevision: escalation.prompt.screenRevision,
      question: escalation.prompt.question,
      command: escalation.prompt.command,
      ...(escalation.prompt.customOptionIndex != null ? { customOptionIndex: escalation.prompt.customOptionIndex } : {}),
      reason: plainReason(escalation.reason),
      options: orderedOptions(escalation.prompt, escalation.recommendedIndex),
      createdAtMs: escalation.createdAtMs,
      ...(escalation.prompt.origin ? { origin: escalation.prompt.origin } : {}),
      ...(isBlockingPrompt(escalation.prompt) ? { blocking: true } : {}),
    };
  });

  // A session is in exactly one section: Needs you > Handling > Sessions. A session with a
  // decision leaves Handling, and several live incidents on one session collapse to one row.
  const fleetWide: ActionEntry[] = [];
  const handlingByRef = new Map<SessionRef, ActionEntry>();
  for (const entry of snapshot.handling) {
    if (!entry.live) continue;
    const ref = entry.sessionRef;
    if (ref === null) {
      fleetWide.push(entry);
      continue;
    }
    if (decisionByRef.has(ref)) continue;
    const prev = handlingByRef.get(ref);
    if (!prev || moreCurrent(entry, prev)) handlingByRef.set(ref, entry);
  }
  const liveHandling = [...fleetWide, ...handlingByRef.values()];
  const handling = [...liveHandling].sort(newestFirst).map(actionView);

  const shownRefs = new Set<SessionRef>(decisionByRef.keys());
  for (const entry of liveHandling) {
    if (entry.sessionRef) shownRefs.add(entry.sessionRef);
  }
  const stallMs = stallThresholdMs(snapshot.rules);
  const sessions = [...fleet.values()]
    .filter((session) => !shownRefs.has(session.sessionRef))
    .map((session) => sessionRow(session, nowMs, stallMs, options.health?.get(session.sessionRef)))
    .sort(
      (a, b) =>
        GLYPH_RANK[a.glyph] - GLYPH_RANK[b.glyph] ||
        Number(b.blocking === true) - Number(a.blocking === true) ||
        b.changedAtMs - a.changedAtMs ||
        a.title.localeCompare(b.title),
    );

  const doneEntries = snapshot.log.filter((entry) => !entry.live).sort(newestFirst);
  const all = doneEntries.map(actionView);
  const handledToday = doneEntries.filter(
    (entry) => entry.createdAtMs >= startOfDayMs,
  ).length;
  const runningCount = [...fleet.values()].filter(
    (session) => groupOf({ attention: session.attention, state: session.state }) === "working",
  ).length;

  const waitingCount = sessions.filter((row) => row.waiting).length;
  const judgingCount = sessions.filter((row) => row.judging).length;
  const blockers = blockerLines(decisions, sessions);

  return {
    statusLine: formatStatusLine(decisions.length, waitingCount, judgingCount),
    headerLine: MODEL_COPY.headerLine(runningCount, handledToday),
    runningCount,
    handledToday,
    waitingCount,
    paused: snapshot.paused,
    setupRequired: snapshot.setupRequired,
    unsupervisedHosts: snapshot.unsupervisedHosts?.length
      ? MODEL_COPY.unsupervisedHosts(snapshot.unsupervisedHosts)
      : null,
    decisions,
    handling,
    sessions,
    blockers,
    log: { visible: all.slice(0, LOG_COLLAPSED_COUNT), all, total: all.length },
    rulesLine: formatRulesLine(snapshot.rules),
    rejected,
  };
}

// ---------------------------------------------------------------------------
// Hold order bands

const GLYPH_BAND: Record<SessionGlyph, RankBand> = {
  needsYou: "blocking",
  failed: "failed",
  unread: "unread",
  working: "working",
  idle: "seen",
};

/** The hold-order band a row's glyph sits in. */
export function bandOfGlyph(glyph: SessionGlyph): RankBand {
  return GLYPH_BAND[glyph];
}

/** The rows as hold-order items, in the view's natural order (blocking first). */
export function holdItemsOf(rows: readonly Pick<SessionRowView, "sessionRef" | "glyph">[]): HoldItem[] {
  return rows.map((row) => ({ key: row.sessionRef, band: GLYPH_BAND[row.glyph] }));
}

// ---------------------------------------------------------------------------
// Session triage: Done / Snooze / Undo, synced through the daemon

export type SnoozePreset = "1h" | "until_0900";

const HOUR_MS = 3_600_000;
/** "Until 09:00" names today only while 09:00 is at least this far away. */
const SNOOZE_MIN_LEAD_MS = 5 * 60_000;

/**
 * When a snooze ends, as UTC epoch ms. `"1h"` is an hour from now; `"until_0900"` is 09:00 local
 * time today when that is at least five minutes away, else 09:00 local time tomorrow. Built from
 * local calendar fields, so a DST change in between still lands on 09:00 on the wall clock.
 */
export function computeSnoozeUntilMs(preset: SnoozePreset, nowDate: Date): number {
  const nowMs = nowDate.getTime();
  if (preset === "1h") return nowMs + HOUR_MS;
  const at = (dayOffset: number) =>
    new Date(nowDate.getFullYear(), nowDate.getMonth(), nowDate.getDate() + dayOffset, 9, 0, 0, 0).getTime();
  const today = at(0);
  return today - nowMs >= SNOOZE_MIN_LEAD_MS ? today : at(1);
}

export type SessionTriageAction = "done" | "snooze1h" | "snoozeUntil0900";

/** Session triage, worded apart from the worktree-lane snooze so the two are never confused. */
export const SESSION_TRIAGE_LABELS: Record<SessionTriageAction, string> = localized({
  en: {
    done: "Mark session done",
    snooze1h: "Snooze session 1 h",
    snoozeUntil0900: "Snooze until 09:00",
  },
  ko: {
    done: "세션 완료로 표시",
    snooze1h: "1시간 미루기",
    snoozeUntil0900: "오전 9시까지 미루기",
  },
});

export const AGENT_CONTROL_API = "/api/v1/agent-control";

/** One agent-control mutation: the route, the team operation it is, and its camelCase body. */
export interface AgentControlRequest<B> {
  readonly method: "POST";
  readonly path: string;
  /** The team-machine operation name (`POST /api/v1/agent-control/team/{op}` takes the same body). */
  readonly op: "triage" | "inboxAnswer" | "clearUnknownDraft";
  readonly body: B;
  /**
   * Routing envelope beside the body (never in it): the host part of the panel row's session ref,
   * so the desktop daemon reaches the pane's machine (through the holder on a standby). Absent
   * for an operation that names no pane.
   */
  readonly hostId?: string;
}

/** The `hostId` envelope of a request about `sessionRef`, empty for a bare id. */
function routedTo(sessionRef: SessionRef): { hostId?: string } {
  const hostId = hostIdOf(sessionRef);
  return hostId ? { hostId } : {};
}

export interface SessionTriageBody {
  readonly requestId: string;
  readonly sessionId: string;
  readonly state: TriageState;
  readonly snoozeUntilMs?: number;
  readonly expectedEpisode?: string;
  readonly expectedRevision?: number;
}

/** The triage fields a mark changes on the session row. `null` clears the field. */
export interface TriagePatch {
  readonly settledAtMs: number | null;
  readonly snoozeUntilMs: number | null;
}

function triageRequest(sessionRef: SessionRef, body: Omit<SessionTriageBody, "sessionId">): AgentControlRequest<SessionTriageBody> {
  const sessionId = backendSessionIdOf(sessionRef);
  return {
    method: "POST",
    path: `${AGENT_CONTROL_API}/sessions/${encodeURIComponent(sessionId)}/triage`,
    op: "triage",
    body: { ...body, sessionId },
    ...routedTo(sessionRef),
  };
}

/** The Done / Snooze mark for the episode the owner is looking at, fenced on its episode and revision. */
export function sessionTriageRequest(
  session: Pick<FleetSession, "sessionRef" | "episodeId" | "triageRevision">,
  action: SessionTriageAction,
  nowDate: Date,
  requestId: string,
): AgentControlRequest<SessionTriageBody> {
  const patch = optimisticTriagePatch(action, nowDate);
  return triageRequest(session.sessionRef, {
    requestId,
    state: action === "done" ? "done" : "snoozed",
    ...(patch.snoozeUntilMs !== null ? { snoozeUntilMs: patch.snoozeUntilMs } : {}),
    ...(session.episodeId != null ? { expectedEpisode: session.episodeId } : {}),
    ...(session.triageRevision !== undefined ? { expectedRevision: session.triageRevision } : {}),
  });
}

/** What the row shows right away for a mark, before the daemon confirms it. */
export function optimisticTriagePatch(action: SessionTriageAction, nowDate: Date): TriagePatch {
  switch (action) {
    case "done":
      return { settledAtMs: nowDate.getTime(), snoozeUntilMs: null };
    case "snooze1h":
      return { settledAtMs: null, snoozeUntilMs: computeSnoozeUntilMs("1h", nowDate) };
    case "snoozeUntil0900":
      return { settledAtMs: null, snoozeUntilMs: computeSnoozeUntilMs("until_0900", nowDate) };
  }
}

/** The daemon's `UndoHandle::SessionTriage` for one mark. */
export interface SessionTriageUndo {
  readonly sessionRef: SessionRef;
  readonly expectedEpisode: string;
  readonly expectedRevision: number;
  readonly previous: TriagePatch;
}

/** Reads a `sessionTriage` undo handle; any other or malformed handle is null. */
export function parseSessionTriageUndo(handle: UndoHandle | null | undefined, sessionRef: SessionRef): SessionTriageUndo | null {
  if (!handle || handle.kind !== "sessionTriage") return null;
  const payload = handle.payload as Record<string, unknown> | null;
  if (!payload || typeof payload !== "object") return null;
  const { expectedEpisode, expectedRevision, previousSettledAtMs, previousSnoozeUntilMs } = payload;
  if (typeof expectedEpisode !== "string" || typeof expectedRevision !== "number") return null;
  const optionalMs = (value: unknown) => (typeof value === "number" ? value : null);
  return {
    sessionRef,
    expectedEpisode,
    expectedRevision,
    previous: { settledAtMs: optionalMs(previousSettledAtMs), snoozeUntilMs: optionalMs(previousSnoozeUntilMs) },
  };
}

/** Undo is `open` fenced on the revision the mark produced: a newer episode or mark is a conflict. */
export function undoSessionTriageRequest(undo: SessionTriageUndo, requestId: string): AgentControlRequest<SessionTriageBody> {
  return triageRequest(undo.sessionRef, {
    requestId,
    state: "open",
    expectedEpisode: undo.expectedEpisode,
    expectedRevision: undo.expectedRevision,
  });
}

/** The owner's answer to one inbox ask. */
export function inboxAnswerRequest(
  askId: string,
  answer: string,
  requestId: string,
  optionIndex?: number,
): AgentControlRequest<InboxAnswerPayload> {
  return {
    method: "POST",
    path: `${AGENT_CONTROL_API}/inbox/${encodeURIComponent(askId)}/answer`,
    op: "inboxAnswer",
    body: { requestId, askId, answer, ...(optionIndex !== undefined ? { optionIndex } : {}) },
  };
}

export interface ClearUnknownDraftBody {
  readonly requestId: string;
  readonly sessionId: string;
  readonly draftRequestId: string;
}

/** Drops a draft held after an unknown-outcome send, so the session's queue can resume. Types nothing. */
export function clearUnknownDraftRequest(
  sessionRef: SessionRef,
  draftRequestId: string,
  requestId: string,
): AgentControlRequest<ClearUnknownDraftBody> {
  const sessionId = backendSessionIdOf(sessionRef);
  return {
    method: "POST",
    path: `${AGENT_CONTROL_API}/sessions/${encodeURIComponent(sessionId)}/clear-unknown-draft`,
    op: "clearUnknownDraft",
    body: { requestId, sessionId, draftRequestId },
    ...routedTo(sessionRef),
  };
}

/** A triage mark shown before the daemon confirms it. */
export interface TriageOverlayEntry {
  readonly requestId: string;
  readonly sessionRef: SessionRef;
  /** The episode the mark was for: a session on another episode is never painted with it. */
  readonly episodeId: string | null;
  /** The triage revision the mark was made against; a newer daemon revision supersedes it. */
  readonly baseRevision: number | null;
  readonly patch: TriagePatch;
}

export type TriageOverlay = ReadonlyMap<SessionRef, TriageOverlayEntry>;

function patchedSession(session: FleetSession, patch: TriagePatch): FleetSession {
  const next: FleetSession = { ...session };
  delete next.settledAtMs;
  delete next.snoozeUntilMs;
  if (patch.settledAtMs !== null) next.settledAtMs = patch.settledAtMs;
  if (patch.snoozeUntilMs !== null) next.snoozeUntilMs = patch.snoozeUntilMs;
  return next;
}

/**
 * Whether the daemon's view of a session has moved past an optimistic mark: another episode, or a
 * triage revision newer than the one the mark was made against. A mark made with no revision is
 * superseded by any revision the daemon reports.
 */
function triageEntrySuperseded(session: FleetSession, entry: TriageOverlayEntry): boolean {
  if ((session.episodeId ?? null) !== entry.episodeId) return true;
  const revision = session.triageRevision;
  if (revision === undefined) return false;
  return entry.baseRevision === null || revision > entry.baseRevision;
}

/**
 * The snapshot with pending marks painted on. An entry only applies while the session is still on
 * the episode it was made for and the daemon has not moved the triage revision past it, so a newer
 * episode (or the daemon's own confirmation) always wins over the optimistic row.
 */
export function withTriageOverlay(snapshot: PanelSnapshot, overlay: TriageOverlay): PanelSnapshot {
  if (overlay.size === 0) return snapshot;
  let changed = false;
  const sessions = snapshot.sessions.map((session) => {
    const entry = overlay.get(session.sessionRef);
    if (!entry || triageEntrySuperseded(session, entry)) return session;
    changed = true;
    return patchedSession(session, entry.patch);
  });
  return changed ? { ...snapshot, sessions } : snapshot;
}

/** Removes the entry a request id made (rollback); the overlay is returned unchanged when none did. */
export function dropTriageRequest(
  overlay: TriageOverlay,
  requestId: string,
): { overlay: TriageOverlay; dropped: TriageOverlayEntry | null } {
  for (const [ref, entry] of overlay) {
    if (entry.requestId !== requestId) continue;
    const next = new Map(overlay);
    next.delete(ref);
    return { overlay: next, dropped: entry };
  }
  return { overlay, dropped: null };
}

/**
 * Drops settled entries (no request in flight) the daemon's sessions have superseded, so a
 * confirmed mark never lingers; the overlay is returned unchanged when nothing was dropped.
 */
export function pruneSettledTriageOverlay(
  overlay: TriageOverlay,
  sessions: readonly FleetSession[],
  inFlight: ReadonlySet<string>,
): TriageOverlay {
  if (overlay.size === 0) return overlay;
  let next: Map<SessionRef, TriageOverlayEntry> | null = null;
  for (const session of sessions) {
    const entry = overlay.get(session.sessionRef);
    if (!entry || inFlight.has(entry.requestId) || !triageEntrySuperseded(session, entry)) continue;
    if (next === null) next = new Map(overlay);
    next.delete(session.sessionRef);
  }
  return next ?? overlay;
}

/** The earliest active snooze end among `sessions`, so one timer can wake the panel exactly then. */
export function nextSnoozeWakeMs(sessions: readonly Pick<FleetSession, "snoozeUntilMs">[], nowMs: number): number | null {
  let next: number | null = null;
  for (const session of sessions) {
    const until = session.snoozeUntilMs;
    if (until !== undefined && until > nowMs && (next === null || until < next)) next = until;
  }
  return next;
}

export const MUTATION_FAILED_EVENT = "mutation.failed";
export const REQUEST_CONFLICT = "REQUEST_CONFLICT";

/** Mirrors `MutationFailedEvent` in `src-tauri/src/remote/machine_protocol.rs`. */
export interface MutationFailedEvent {
  readonly type: typeof MUTATION_FAILED_EVENT;
  readonly requestId: string;
  /** The operation that failed (`triage`, `scheduledSend`, ...). */
  readonly kind: string;
  readonly code: string;
  readonly message: string;
  readonly rollbackRevision?: number;
}

function recordOf(value: unknown): Record<string, unknown> | null {
  return value && typeof value === "object" && !Array.isArray(value) ? (value as Record<string, unknown>) : null;
}

/** A `mutation.failed` machine event (raw text, the event envelope, or its payload), else null. */
export function parseMutationFailedEvent(frame: unknown): MutationFailedEvent | null {
  let value = frame;
  if (typeof frame === "string") {
    try {
      value = JSON.parse(frame);
    } catch {
      return null;
    }
  }
  const top = recordOf(value);
  if (!top || ![top.type, top.kind, top.event].includes(MUTATION_FAILED_EVENT)) return null;
  const body = recordOf(top.payload) ?? recordOf(top.data) ?? top;
  if (typeof body.requestId !== "string" || typeof body.code !== "string") return null;
  return {
    type: MUTATION_FAILED_EVENT,
    requestId: body.requestId,
    kind: typeof body.kind === "string" && body.kind !== MUTATION_FAILED_EVENT ? body.kind : "",
    code: body.code,
    message: typeof body.message === "string" ? body.message : "",
    ...(typeof body.rollbackRevision === "number" ? { rollbackRevision: body.rollbackRevision } : {}),
  };
}

// ---------------------------------------------------------------------------
// Canonical delivery state pills

/** Refusal codes that mean "not yet", never "failed": they map to the queue reason they wait on. */
const QUEUE_ALIASES: Readonly<Record<string, string>> = {
  BUSY: "AGENT_BUSY",
  CONTROL_CONFLICT: "HUMAN_DRAFT_PRESENT",
  OFFLINE: "OFFLINE_OR_THROTTLED",
  THROTTLED: "OFFLINE_OR_THROTTLED",
  RATE_LIMITED: "OFFLINE_OR_THROTTLED",
  MACHINE_OFFLINE: "OFFLINE_OR_THROTTLED",
  HOST_OFFLINE: "OFFLINE_OR_THROTTLED",
};

/** `HumanDraftUnknown`, `humanDraftUnknown` and `HUMAN_DRAFT_UNKNOWN` all read as the wire value. */
function wireCode(code: string): string {
  return code.replace(/([a-z0-9])([A-Z])/g, "$1_$2").toUpperCase();
}

/** The queue reason a code waits on, or null when the code is not a wait. */
export function queueReasonOf(code: string): string | null {
  const wire = wireCode(code);
  // A pane with no agent refuses a send outright ("start an agent first"): that is no wait.
  if (isQueueReason(wire) && wire !== "NO_AGENT") return wire;
  return QUEUE_ALIASES[wire] ?? null;
}

/** A refused or failed send, read canonically: a wait is queued, an unknown outcome held, else failed. */
export function deliveryStateOfRefusal(code: string, message: string): CanonicalDeliveryState {
  const reason = queueReasonOf(code);
  return reason ? { state: "queued", reason } : failedDeliveryState(code, message);
}

export type DeliveryTone = "sent" | "queued" | "failed" | "unknown";

export interface DeliveryPillView {
  readonly tone: DeliveryTone;
  readonly label: string;
  /** Resending is only offered for a send that definitely did not land. */
  readonly resendAllowed: boolean;
}

export const UNKNOWN_DELIVERY_LABEL = "unknown(held) \u2014 do not resend";

const DELIVERY_WORDS: Readonly<Record<MailLanguage, { sent: string; queued: (why: string) => string; failed: (why: string) => string; unknown: string }>> = {
  en: { sent: "sent", queued: (why) => `queued(${why})`, failed: (why) => `failed(${why})`, unknown: UNKNOWN_DELIVERY_LABEL },
  ko: { sent: "보냄", queued: (why) => `대기(${why})`, failed: (why) => `실패(${why})`, unknown: "결과 알 수 없음(보관) \u2014 다시 보내지 마세요" },
};

export function deliveryPill(state: CanonicalDeliveryState, language: MailLanguage = appLanguage()): DeliveryPillView {
  const words = DELIVERY_WORDS[language];
  switch (state.state) {
    case "sent":
      return { tone: "sent", label: words.sent, resendAllowed: false };
    case "queued": {
      const wire = wireCode(state.reason);
      return { tone: "queued", label: words.queued(queueReasonPill(QUEUE_ALIASES[wire] ?? wire, language)), resendAllowed: false };
    }
    case "failed":
      return { tone: "failed", label: words.failed(plainReason(state.message.trim() || state.code)), resendAllowed: true };
    case "unknown":
      return { tone: "unknown", label: words.unknown, resendAllowed: false };
  }
}

/**
 * The session's last send from its `deliveryState` field: the canonical state as JSON (with an
 * optional `draftRequestId`), or a bare queue reason / refusal code from an older host.
 */
export function sessionDeliveryOf(
  session: Pick<FleetSession, "deliveryState">,
): { state: CanonicalDeliveryState; draftRequestId: string | null } | null {
  const raw = session.deliveryState?.trim();
  if (!raw) return null;
  if (raw.startsWith("{")) {
    try {
      const value: unknown = JSON.parse(raw);
      const state = parseCanonicalDeliveryState(value);
      const draftRequestId = recordOf(value)?.draftRequestId;
      return state ? { state, draftRequestId: typeof draftRequestId === "string" ? draftRequestId : null } : null;
    } catch {
      return null;
    }
  }
  if (isOutcomeUnknownCode(raw)) return { state: unknownDeliveryState(OPERATION_OUTCOME_UNKNOWN, ""), draftRequestId: null };
  const reason = queueReasonOf(raw);
  return reason ? { state: { state: "queued", reason }, draftRequestId: null } : null;
}

export interface HeldDraftView {
  /** The draft's outcome is unknown (`HumanDraftUnknown`): only the owner can clear it. */
  readonly unknown: boolean;
  /** The request id of the held send, when the host named it (needed to clear it). */
  readonly draftRequestId: string | null;
}

/** A send held behind the owner's draft, or null. */
export function heldDraftOf(
  session: Pick<FleetSession, "draftHeld">,
  delivery: { state: CanonicalDeliveryState; draftRequestId: string | null } | null,
): HeldDraftView | null {
  const reason = delivery?.state.state === "queued" ? queueReasonOf(delivery.state.reason) : null;
  const draftReason = reason === "HUMAN_DRAFT_PRESENT" || reason === "HUMAN_DRAFT_UNKNOWN";
  if (session.draftHeld !== true && !draftReason) return null;
  return { unknown: reason === "HUMAN_DRAFT_UNKNOWN", draftRequestId: delivery?.draftRequestId ?? null };
}

// ---------------------------------------------------------------------------
// Mentions (D11)

/** What a mention can name: the fields the resolver reads. */
export type MentionTarget = Pick<FleetSession, "sessionRef" | "title" | "hostLabel">;

export interface AmbiguousMention {
  /** The matched text including the leading "@". */
  mention: string;
  candidates: SessionRef[];
}

export interface ParsedMentions {
  /** Uniquely resolved sessions, in order of first mention. */
  targets: SessionRef[];
  /** Mentions matching several sessions; never guessed. */
  ambiguous: AmbiguousMention[];
}

const NAME_CHAR = /[A-Za-z0-9_-]/;

function slug(text: string): string {
  return text.trim().toLowerCase().replace(/\s+/g, "-");
}

function backendId(ref: SessionRef): string {
  return ref.slice(ref.indexOf(":") + 1);
}

function exactNames(session: MentionTarget): string[] {
  return [
    `${session.title} · ${session.hostLabel}`,
    session.title,
    session.sessionRef,
    slug(session.title),
    backendId(session.sessionRef),
  ].map((name) => name.toLowerCase());
}

function resolveAt(
  rest: string,
  sessions: readonly MentionTarget[],
): { length: number; refs: SessionRef[] } | null {
  const lower = rest.toLowerCase();

  // 1) Longest exact name followed by a word boundary ("@Roblox build please").
  let best = 0;
  let refs: SessionRef[] = [];
  for (const session of sessions) {
    for (const name of exactNames(session)) {
      if (!name || !lower.startsWith(name)) continue;
      if (NAME_CHAR.test(rest.charAt(name.length))) continue;
      if (name.length > best) {
        best = name.length;
        refs = [session.sessionRef];
      } else if (name.length === best && !refs.includes(session.sessionRef)) {
        refs.push(session.sessionRef);
      }
    }
  }
  if (best > 0) return { length: best, refs };

  // 2) Unique-or-ambiguous prefix of the typed token ("@roblox").
  const token = /^[^\s@]+/.exec(rest)?.[0];
  if (!token) return null;
  const prefix = token.toLowerCase();
  const matches = sessions
    .filter((session) =>
      [slug(session.title), backendId(session.sessionRef).toLowerCase()].some((name) =>
        name.startsWith(prefix),
      ),
    )
    .map((session) => session.sessionRef);
  return matches.length > 0 ? { length: token.length, refs: [...new Set(matches)] } : null;
}

export function parseMentions(text: string, sessions: readonly MentionTarget[]): ParsedMentions {
  const targets: SessionRef[] = [];
  const ambiguous: AmbiguousMention[] = [];
  let i = 0;
  while (i < text.length) {
    const at = text.indexOf("@", i);
    if (at < 0) break;
    const resolved = resolveAt(text.slice(at + 1), sessions);
    if (!resolved) {
      i = at + 1;
      continue;
    }
    const mention = text.slice(at, at + 1 + resolved.length);
    if (resolved.refs.length === 1) {
      if (!targets.includes(resolved.refs[0])) targets.push(resolved.refs[0]);
    } else {
      ambiguous.push({ mention, candidates: resolved.refs });
    }
    i = at + 1 + resolved.length;
  }
  return { targets, ambiguous };
}
