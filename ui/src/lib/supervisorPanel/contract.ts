// Frozen shared contract for the autonomous supervisor panel. Mirrors
// crates/ferryx-hub/src/supervisor/panel_contract.rs (wire shape, camelCase).
// Routes, commands and events: docs/plans/SUPERVISOR_PANEL_CONTRACT.md.
import type { LaneLifecycleModel } from '../sidebarPersistence';
import type { GoalBlock, SupervisorRunState } from '../unifiedSupervisor';
import type { PrCheck, PrLaneStatus } from './prLane';

/** `<hostId>:<backendSessionId>` */
export type SessionRef = string;

export type HealthKind =
  | { type: 'healthy' }
  | { type: 'upstreamError'; status: number | null }
  | { type: 'quota'; resetAtMs: number | null }
  | { type: 'stalled'; sinceMs: number }
  | { type: 'failed'; reason: string };

export interface SessionHealth {
  sessionRef: SessionRef;
  kind: HealthKind;
  observedAtMs: number;
}

export type PromptKind = 'question' | 'permission' | 'approval';

export type PromptOrigin = 'screen' | 'hook' | 'osc' | 'workerBlocked' | 'inboxAsk' | 'inboxSecret';

export interface SecretPromptMeta {
  name: string;
  ephemeralPubkeyB64: string;
  machineAttachPubkeyB64: string;
}

export interface PendingPrompt {
  promptId: string;
  kind: PromptKind;
  question: string;
  command: string | null;
  options: string[];
  screenRevision: string | null;
  /** The option a typed answer goes to, when the prompt takes one. */
  customOptionIndex?: number;
  origin?: PromptOrigin;
  replaceKey?: string;
  blocking?: boolean;
  secretMeta?: SecretPromptMeta;
}

export type FleetSessionState = 'working' | 'blocked' | 'idle' | 'unknown';

/** The independent facts the daemon judges a session's attention group from. */
export interface AttentionAxes {
  demand: 'none' | 'question' | 'approval' | 'error';
  activity: 'working' | 'stopped' | 'unknown';
  completion: 'reported' | 'none';
  read: 'read' | 'unread';
  ownership: 'owner' | 'delegated' | 'supervisor';
}

/** The one group every surface shows a session under (Rust `attention_group`). */
export type AttentionGroup = 'needsYou' | 'unread' | 'working' | 'seen';

export interface Attention {
  axes: AttentionAxes;
  group: AttentionGroup;
}

export interface FleetSession {
  sessionRef: SessionRef;
  hostId: string;
  hostLabel: string;
  title: string;
  cwd: string;
  agent: string;
  state: FleetSessionState;
  stateSource: string;
  /** ms epoch when the current state was entered (daemon `stateSince`). */
  stateSinceMs: number | null;
  /** ms epoch when the screen revision last changed (daemon `screenChangedAt`). */
  screenChangedAtMs: number | null;
  pendingPrompt: PendingPrompt | null;
  lastAssistantLine: string | null;
  updatedAtMs: number;
  stale: boolean;
  /** Telemetry-derived health; only `failed` is produced (agent died mid-turn). Absent otherwise. */
  health?: HealthKind;
  /** The daemon's attention axes and group. Absent from older peers (`groupOf` maps `state`). */
  attention?: Attention;
  /** Why the session stopped, in one line. Absent from older peers and for a pane with nothing to say. */
  reason?: string | null;
  episodeId?: string | null;
  completedAtMs?: number | null;
  lastSeenAtMs?: number | null;
  leaseExpiresAtMs?: number | null;
  outcome?: 'done' | 'error' | null;
  workspaceId?: string | null;
  settledAtMs?: number;
  snoozeUntilMs?: number;
  triageRevision?: number;
  lastAction?: string;
  summaryText?: string;
  summaryUpdatedAtMs?: number;
  summaryStale?: boolean;
  accountId?: string;
  accountLabel?: string;
  hostResourceRef?: string;
  deliveryState?: string;
  draftHeld?: boolean;
  /** Why the supervisor cannot answer or recover this session. Absent when it can. */
  unsupervised?: 'hostUnreachable' | 'unknownAgent' | 'noAgentEvents' | 'promptNotReported';
}

export type ActionKind =
  | 'answered'
  | 'retried'
  | 'resumed'
  | 'cancelled'
  | 'stopped'
  | 'ruleChanged'
  | 'finished'
  | 'escalated';

export interface EvidenceRef {
  kind: string;
  id: string;
}

export type UndoHandle =
  | {
      kind: 'sessionTriage';
      payload: {
        sessionId: string;
        expectedEpisode: string;
        expectedRevision: number;
        previousSettledAtMs: number | null;
        previousSnoozeUntilMs: number | null;
      };
    }
  | { kind: string; payload: unknown };

export interface ActionEntry {
  id: number;
  incidentKey: string;
  sessionRef: SessionRef | null;
  kind: ActionKind;
  summary: string;
  basis: string;
  evidence: EvidenceRef[];
  undo: UndoHandle | null;
  /** True while the incident is still being handled. */
  live: boolean;
  createdAtMs: number;
  updatedAtMs: number;
}

export interface Escalation {
  sessionRef: SessionRef;
  prompt: PendingPrompt;
  /**
   * Index into `prompt.options`; absent when the supervisor recommends none (a spend offer with
   * no option that declines it). Then nothing answers it in one tap.
   */
  recommendedIndex?: number;
  reason: string;
  createdAtMs: number;
}

export type AnswerDecision =
  | { type: 'answer'; optionIndex: number; basis: string }
  | { type: 'escalate'; recommendedIndex: number; reason: string };

export type RuleKind =
  | 'upstreamRetry'
  | 'stallRestart'
  | 'quotaResume'
  | 'askBeforeIrreversible';

export interface RuleScope {
  repo: string | null;
  hostId: string | null;
  agent: string | null;
}

export interface StandingRule {
  id: number;
  scope: RuleScope;
  kind: RuleKind;
  /**
   * upstreamRetry {backoffSecs:number[], thenEverySecs} | stallRestart {thresholdSecs, maxRestarts}
   * | quotaResume {fallbackSecs, nextAccount?: boolean (default false)} | askBeforeIrreversible {enabled}
   */
  params: Record<string, unknown>;
  createdFromMessageId: string | null;
  createdAtMs: number;
}

export interface PanelSnapshot {
  decisions: Escalation[];
  /** Live action entries (`live === true`). */
  handling: ActionEntry[];
  sessions: FleetSession[];
  /** Labels of paired computers whose sessions the supervisor may not see. */
  unsupervisedHosts?: string[];
  log: ActionEntry[];
  rules: StandingRule[];
  paused: boolean;
  setupRequired: boolean;
  /** Every supervisor goal the owner should see. Absent from an older hub's snapshot. */
  work?: WorkItem[];
}

/** Who a supervisor goal is for: the owner, a cron fix the hub opened, or other hub work. */
export type WorkOrigin = 'owner' | 'cron' | 'system';

/** One supervisor goal in the panel's work list, with what done means for it. */
export interface WorkItem {
  goalId: string;
  title: string;
  runState: SupervisorRunState;
  origin: WorkOrigin;
  /** The goal's requirement texts, in the order they were set. */
  doneMeans: string[];
  /** Why the goal is in its state. */
  detail: string | null;
  /** Active typed stop reasons; absent from an older hub. */
  blocks?: GoalBlock[];
  updatedAtMs: number;
}

// Route payloads.
/** Who acts next on a PR; the declaration order is the lane order. */
export type PrLaneKind = 'waits_on_owner' | 'agent_working' | 'failing' | 'pending';

export type PrCheckState = 'success' | 'failure' | 'pending' | 'none';

export interface PullRequest {
  url: string;
  title: string;
  number: number;
  repo: string;
  headRefName: string;
  isDraft: boolean;
  reviewDecision: string | null;
  checks: PrCheckState;
  reviewRequested: boolean;
  updatedAt: string;
  lane: PrLaneKind;
  /** The individual checks behind `checks`; absent from an older hub. */
  prChecks?: readonly PrCheck[];
}

/** `GET /api/v1/supervisor/prs` and the `panel.prs` frame. */
export interface PrLane {
  /** Ordered: waits_on_owner first. */
  prs: PullRequest[];
  /** `gh_missing` | `gh_unauthenticated` | `gh_failed` when the fetch failed; null otherwise. */
  outage: string | null;
  refreshedAtMs: number;
  /** The typed reading of the lane (`PrLaneFeed`); absent from an older hub. */
  status?: PrLaneStatus;
}

export interface FleetSessionsResponse {
  sessions: FleetSession[];
}

export interface ConverseRequest {
  text: string;
  /** SessionRefs of `@session` mentions. */
  mentions: SessionRef[];
  requestId: string;
}

export interface PauseRequest {
  paused: boolean;
}

export interface AnswerRequest {
  promptId: string;
  screenRevision: string | null;
  optionIndex: number;
}

// Owner event frames on /api/v1/events.
export type PanelEvent =
  | { type: 'panel.decision'; sessionRef: SessionRef; decision: Escalation | null }
  | { type: 'panel.action'; action: ActionEntry }
  | { type: 'panel.session'; session?: FleetSession }
  | { type: 'panel.sessionRemoved'; sessionRef: SessionRef }
  | { type: 'panel.resync'; reason: string; skipped?: number | null; sessionRef?: SessionRef | null }
  | { type: 'panel.rules'; rules: StandingRule[] }
  | { type: 'panel.prs'; lane: PrLane }
  | { type: 'panel.lanes'; model: LaneLifecycleModel };

/** Text sent to resume a session; null means unknown agent, escalate instead. */
export function resumeText(agent: string): string | null {
  switch (agent) {
    case 'claude':
    case 'claude-code':
    case 'codex':
      return 'continue';
    default:
      return null;
  }
}
