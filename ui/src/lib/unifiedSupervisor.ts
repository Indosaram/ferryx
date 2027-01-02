// The unified supervisor's pure model, shared by the desktop panel and the phone home: the
// snapshot's `supervisor` part (identity, projects, goals), the wait/next-action
// wording, request envelopes and typed results. No Tauri or transport imports.
//
// Wire shapes mirror the hub's request service (crates/ferryx-hub-engine/src/supervisor/request.rs).

export type SupervisorRunState =
  | "ready"
  | "dispatching"
  | "running"
  | "waiting_children"
  | "waiting_event"
  | "awaiting_owner"
  | "verifying"
  | "completed"
  | "paused"
  | "degraded"
  | "delivery_uncertain"
  | "cancelled";

export type UnifiedWait = {
  waitId: string;
  kind: string;
  childGoalId: string | null;
  eventKey: string | null;
};

export type GoalBlock = {
  kind: string;
  releaser: string;
  sinceMs: number;
  limitMs?: number;
  detail?: string;
  actions: string[];
};

/** One goal as `goal_receipt` reports it. */
export type UnifiedGoal = {
  goalId: string;
  supervisorId: string;
  projectId: string;
  laneKey: string;
  title: string;
  runState: string;
  stateDetail: string | null;
  revision: number;
  pendingWaits: UnifiedWait[];
  nextTrigger: string | null;
  updatedAt: string;
  mode: string | null;
  turnLimit: number | null;
  turnsUsed: number | null;
  /** The persisted operation grant; null when the hub could not read it. */
  grant: string[] | null;
  /** Active typed stop reasons; absent from an older hub. */
  blocks?: GoalBlock[];
};

export type UnifiedProject = { projectId: string; name: string };

export type UnifiedSupervisorView = {
  identity: { supervisorId: string; ownerPrincipal: string } | null;
  projects: UnifiedProject[];
  goals: UnifiedGoal[];
  /** The snapshot read failed: `{code, message}` from the hub. */
  error: { code: string; message: string } | null;
};

/**
 * How a surface reaches the designated supervisor host right now. `standby`: the machine is
 * reachable but another computer of the account holds the supervisor lease.
 */
export type SupervisorConnection = "live" | "unavailable" | "disconnected" | "standby";

/** 409 refusal of a standby machine: the account supervisor runs on `holderMachineId`. */
export const SUPERVISOR_STANDBY = "SUPERVISOR_STANDBY";

function record(value: unknown): Record<string, unknown> | null {
  return value && typeof value === "object" && !Array.isArray(value) ? (value as Record<string, unknown>) : null;
}

function text(value: unknown): string | null {
  return typeof value === "string" ? value : null;
}

function integer(value: unknown): number | null {
  return typeof value === "number" && Number.isSafeInteger(value) ? value : null;
}

function normalizeWait(value: unknown): UnifiedWait | null {
  const raw = record(value);
  const waitId = text(raw?.waitId);
  if (!raw || !waitId) return null;
  return { waitId, kind: text(raw.kind) ?? "", childGoalId: text(raw.childGoalId), eventKey: text(raw.eventKey) };
}

function normalizeBlock(value: unknown): GoalBlock | null {
  const raw = record(value);
  const kind = text(raw?.kind);
  const releaser = text(raw?.releaser);
  const sinceMs = integer(raw?.sinceMs);
  if (!raw || !kind || !releaser || sinceMs === null) return null;
  const limitMs = integer(raw.limitMs);
  const detail = text(raw.detail);
  const actions = Array.isArray(raw.actions) ? raw.actions.filter((item): item is string => typeof item === "string") : [];
  return {
    kind,
    releaser,
    sinceMs,
    ...(limitMs !== null ? { limitMs } : {}),
    ...(detail !== null ? { detail } : {}),
    actions,
  };
}

function normalizeBlocks(value: unknown): GoalBlock[] | undefined {
  if (!Array.isArray(value)) return undefined;
  return value.flatMap((item) => normalizeBlock(item) ?? []);
}

export function normalizeGoal(value: unknown): UnifiedGoal | null {
  const raw = record(value);
  const goalId = text(raw?.goalId);
  const revision = integer(raw?.revision);
  if (!raw || !goalId || revision === null) return null;
  const blocks = normalizeBlocks(raw.blocks);
  return {
    goalId,
    supervisorId: text(raw.supervisorId) ?? "",
    projectId: text(raw.projectId) ?? "",
    laneKey: text(raw.laneKey) ?? "",
    title: text(raw.title) ?? "",
    runState: text(raw.runState) ?? "",
    stateDetail: text(raw.stateDetail),
    revision,
    pendingWaits: Array.isArray(raw.pendingWaits) ? raw.pendingWaits.flatMap((wait) => normalizeWait(wait) ?? []) : [],
    nextTrigger: text(raw.nextTrigger),
    updatedAt: text(raw.updatedAt) ?? "",
    mode: text(raw.mode),
    turnLimit: integer(raw.turnLimit),
    turnsUsed: integer(raw.turnsUsed),
    grant: Array.isArray(raw.grant) ? raw.grant.filter((item): item is string => typeof item === "string") : null,
    ...(blocks !== undefined ? { blocks } : {}),
  };
}

/** The snapshot's `supervisor` part; null for an older daemon or a closed hub. */
export function normalizeUnified(value: unknown): UnifiedSupervisorView | null {
  const raw = record(value);
  if (!raw) return null;
  const identity = record(raw.identity);
  const supervisorId = text(identity?.supervisorId);
  const ownerPrincipal = text(identity?.ownerPrincipal);
  const error = record(raw.error);
  return {
    identity: supervisorId && ownerPrincipal ? { supervisorId, ownerPrincipal } : null,
    projects: Array.isArray(raw.projects)
      ? raw.projects.flatMap((item) => {
          const project = record(item);
          const projectId = text(project?.projectId);
          return projectId ? [{ projectId, name: text(project?.name) ?? projectId }] : [];
        })
      : [],
    goals: Array.isArray(raw.goals) ? raw.goals.flatMap((goal) => normalizeGoal(goal) ?? []) : [],
    error: error && typeof error.code === "string" ? { code: error.code, message: text(error.message) ?? "" } : null,
  };
}

export const CLOSED_RUN_STATES: ReadonlySet<string> = new Set(["completed", "cancelled"]);

/** Lane-key prefix of lanes the supervisor created (supervisor.rs `LANE_KEY_PREFIX`). */
export const LANE_KEY_PREFIX = "sv-";

function clockOf(iso: string): string | null {
  const at = Date.parse(iso);
  if (Number.isNaN(at)) return null;
  const date = new Date(at);
  return `${String(date.getHours()).padStart(2, "0")}:${String(date.getMinutes()).padStart(2, "0")}`;
}

/** The concrete wait or next action of one goal, in one sentence. */
export function goalWaitLine(goal: UnifiedGoal): string {
  const detail = goal.stateDetail ? ` (${goal.stateDetail})` : "";
  const children = goal.pendingWaits.filter((wait) => wait.kind === "child_goal").map((wait) => wait.childGoalId ?? wait.waitId);
  const events = goal.pendingWaits.filter((wait) => wait.kind === "external_event").map((wait) => wait.eventKey ?? wait.waitId);
  let line: string;
  switch (goal.runState) {
    case "ready":
      line = "Queued: the hub dispatcher sends its next instruction to the worker.";
      break;
    case "dispatching":
      line = "Sending the instruction to the worker now.";
      break;
    case "running":
      line = "The worker is running; the supervisor waits for its turn to settle.";
      break;
    case "waiting_children":
      line = `Waiting on ${children.length} child goal${children.length === 1 ? "" : "s"}${children.length ? `: ${children.join(", ")}` : ""}. No model call until one settles.`;
      break;
    case "waiting_event":
      line = `Waiting on ${events.length ? events.join(", ") : "an external event"}. No model call until it arrives.`;
      break;
    case "awaiting_owner":
      return `Needs your decision${detail}. Nothing is sent to a worker until you approve.`;
    case "verifying":
      line = "Checking the result against the goal's requirements.";
      break;
    case "paused":
      return `Paused${detail}. Nothing is sent until you resume; the worker keeps running.`;
    case "degraded":
      return `Degraded${detail}. Nothing is sent automatically.`;
    case "delivery_uncertain":
      return `The last instruction may not have arrived${detail}. It is never resent on its own: check the worker, then say whether it got the instruction.`;
    case "completed":
      return "Completed: the requirements were verified.";
    case "cancelled":
      return `Cancelled${detail}.`;
    default:
      return `${goal.runState.replace(/_/g, " ") || "Unknown state"}${detail}.`;
  }
  const next = goal.nextTrigger ? clockOf(goal.nextTrigger) : null;
  return next ? `${line} Next check at ${next}.` : line;
}

export type GoalControls = {
  pause: boolean;
  resume: boolean;
  cancel: boolean;
  approve: boolean;
  correct: boolean;
  /** The owner's answer to an uncertain delivery (request.rs `resolve_delivery`). */
  resolveDelivery: boolean;
};

/** Which owner controls a goal offers in its current state. The hub still decides. */
export function goalControls(goal: UnifiedGoal): GoalControls {
  const open = !CLOSED_RUN_STATES.has(goal.runState);
  const detail = goal.stateDetail ?? "";
  return {
    pause: open && goal.runState !== "paused",
    resume: goal.runState === "paused",
    cancel: open,
    // An approval never restores a revoked grant nor raises a spent budget (request.rs `approve`).
    approve: goal.runState === "awaiting_owner" && !detail.startsWith("GRANT_REVOKED") && !detail.startsWith("TURN_LIMIT"),
    correct: open,
    resolveDelivery: goal.runState === "delivery_uncertain",
  };
}

/** A request envelope `{requestId, projectId?, goalId?, expectedRevision?, action, payload}`. */
export type SupervisorEnvelope = {
  requestId: string;
  projectId?: string;
  goalId?: string;
  expectedRevision?: number;
  action: string;
  payload: Record<string, unknown>;
};

export type SupervisorSurface = "desktop" | "phone";

let requestCounter = 0;

/** A fresh request id (1-256 printable characters); the hub dedupes admissions by it. */
export function newRequestId(surface: SupervisorSurface, action: string): string {
  requestCounter += 1;
  const random = globalThis.crypto?.randomUUID?.() ?? `${Date.now().toString(36)}-${requestCounter}`;
  return `${surface}-${action}-${random}`;
}

export type GoalAction = "pause" | "resume" | "cancel" | "approve" | "retry" | "correct" | "resolve_delivery";

/** A goal action always carries the goal's revision as the compare-and-set. */
export function goalEnvelope(
  surface: SupervisorSurface,
  goal: Pick<UnifiedGoal, "goalId" | "projectId" | "revision">,
  action: GoalAction,
  payload: Record<string, unknown> = {},
): SupervisorEnvelope {
  return {
    requestId: newRequestId(surface, action),
    ...(goal.projectId ? { projectId: goal.projectId } : {}),
    goalId: goal.goalId,
    expectedRevision: goal.revision,
    action,
    payload,
  };
}

/** Operations an owner's natural-language request may use by itself (admission BASELINE). */
export const BASELINE_OPERATIONS = ["edit", "test", "commit"] as const;
/** The verifier a request gets when the owner names no check: the owner decides completion. */
export const OWNER_REVIEW_VERIFIER = "owner review";

export type SubmitDraft = { text: string; doneWhen: string; verifier: string };

function titleOf(text: string): string {
  const first = text.trim().split(/\r?\n/)[0]?.trim() ?? "";
  return first.length > 80 ? `${first.slice(0, 79)}…` : first;
}

/**
 * A submit envelope from the composer. The owner's words go verbatim; the single requirement is
 * the owner's "done when" (or the request itself) checked by the named verifier.
 */
export function submitEnvelope(requestId: string, projectId: string | null, draft: SubmitDraft): SupervisorEnvelope {
  const request = draft.text.trim();
  return {
    requestId,
    ...(projectId ? { projectId } : {}),
    action: "submit",
    payload: {
      request,
      work: {
        title: titleOf(request),
        instruction: request,
        requirements: [{ id: "r1", text: draft.doneWhen.trim() || request, verifier: draft.verifier.trim() || OWNER_REVIEW_VERIFIER }],
        operations: [...BASELINE_OPERATIONS],
      },
    },
  };
}

export function adoptEnvelope(surface: SupervisorSurface, laneKey: string, projectId: string | null): SupervisorEnvelope {
  return { requestId: newRequestId(surface, "adopt"), ...(projectId ? { projectId } : {}), action: "adopt", payload: { laneKey } };
}

export function teachEnvelope(surface: SupervisorSurface, textValue: string): SupervisorEnvelope {
  return { requestId: newRequestId(surface, "teach"), action: "teach", payload: { text: textValue.trim() } };
}

export function forgetEnvelope(surface: SupervisorSurface, memoryId: string): SupervisorEnvelope {
  return { requestId: newRequestId(surface, "forget"), action: "forget", payload: { memoryId } };
}

/** What a harness reports it can do (hub `HarnessInfo`). */
export type OrchestrationHarness = {
  id: string;
  label: string;
  available: boolean;
  unavailableReason: string | null;
  steer: boolean;
  resume: boolean;
  images: boolean;
  mcp: boolean;
  models: string[];
};

export type OrchestrationRun = { attempt: number; harnessId: string; accountId: string; state: string };

export type OrchestrationGoal = {
  goalId: string;
  title: string;
  runState: string;
  reason: string | null;
  waitingOn: string[];
  tokens: number;
  run: OrchestrationRun | null;
  blocks?: GoalBlock[];
};

export type OrchestrationPart = OrchestrationGoal & { key: string; role: string; writeScope: string[] };

export type OrchestrationParent = OrchestrationGoal & { parts: OrchestrationPart[] };

export type RuleDecision = "allow" | "ask" | "deny";

export type CoreState = "none" | "running" | "fallback" | "stopped";

export type BacklogItemState = "queued" | "started" | "question";

export type OrchestrationBacklogItem = {
  itemId: string;
  title: string;
  projectName: string | null;
  /** 0 (starts first) to 3. */
  priority: number;
  state: BacklogItemState;
  reason: string | null;
};

/** The open backlog in start order, its settings and why nothing starts now. */
export type OrchestrationBacklog = {
  items: OrchestrationBacklogItem[];
  maxOpen: number | null;
  paused: boolean;
  blockedReason: string | null;
};

/** One delivery of finished work. `state` stays open: a newer hub may add states. */
export type OrchestrationDelivery = {
  goalId: string;
  projectId: string;
  title: string;
  state: string;
  reason: string | null;
  target: string | null;
  mergedCommit: string | null;
  prUrl: string | null;
  canAnswer: boolean;
  canRetry: boolean;
};

export type DeliveryMode = "local" | "local_push" | "pr";

/** `deliveryMode` is in effect; `deliveryModeSet` is the project's own choice, if any. */
export type OrchestrationProject = UnifiedProject & { deliveryMode: string | null; deliveryModeSet: string | null };

export type OrchestrationView = {
  /** Stored delivery choices, `projectId` "" for every project; null from an older hub. */
  deliveryModes: { projectId: string; mode: string }[] | null;
  /** Null from an older hub. */
  deliveries: OrchestrationDelivery[] | null;
  /** Null from an older hub, which has no backlog. */
  backlog: OrchestrationBacklog | null;
  parents: OrchestrationParent[];
  harnesses: OrchestrationHarness[];
  harnessError: string | null;
  core: {
    core: string | null;
    coreModel: string | null;
    fallback: string | null;
    fallbackModel: string | null;
    state: CoreState;
    reason: string | null;
  };
  limits: { harnessId: string; accountId: string; maxRunning: number }[];
  /** The owner's own program per harness; a harness without one is found by the hub. */
  bins: { harnessId: string; path: string }[];
  projects: OrchestrationProject[];
  ruleActions: string[];
  rules: { projectId: string; action: string; decision: RuleDecision }[];
  usage: { goalLimit: number | null; dayLimit: number | null; tokensToday: number };
  stoppedAt: string | null;
  /** Enabled scheduled jobs on the owner's other computers; empty from an older hub. */
  jobsElsewhere: string[];
};

/** The `orchestration` request operations (hub `OwnerChange` plus view, stop and resume). */
export type OrchestrationOp =
  | { op: "view" | "stop" | "resume" }
  | { op: "setCore"; core: string | null; coreModel: string | null; fallback: string | null; fallbackModel: string | null }
  | { op: "setLimit"; harnessId: string; accountId: string; maxRunning: number | null }
  | { op: "setBin"; harnessId: string; path: string | null }
  | { op: "setRule"; projectId: string; action: string; decision: RuleDecision | null }
  | { op: "setUsageLimit"; scope: "goal" | "day"; maxTokens: number | null }
  | { op: "setBacklogPriority"; itemId: string; priority: number }
  | { op: "cancelBacklogItem"; itemId: string }
  | { op: "answerBacklogItem"; itemId: string; text: string }
  | { op: "setBacklogPaused"; paused: boolean }
  | { op: "setBacklogLimit"; maxOpen: number }
  | { op: "setDelivery"; projectId: string; mode: DeliveryMode | null }
  | { op: "answerDelivery"; goalId: string; approve: boolean }
  | { op: "retryDelivery"; goalId: string };

export function orchestrationEnvelope(surface: SupervisorSurface, operation: OrchestrationOp): SupervisorEnvelope {
  return { requestId: newRequestId(surface, "orchestration"), action: "orchestration", payload: { ...operation } };
}

function records(value: unknown): Record<string, unknown>[] {
  return Array.isArray(value) ? value.map(record).filter((item) => item !== null) : [];
}

function strings(value: unknown): string[] {
  return Array.isArray(value) ? value.filter((item): item is string => typeof item === "string") : [];
}

function orchestrationGoal(raw: Record<string, unknown>): OrchestrationGoal {
  const run = record(raw.run);
  const blocks = normalizeBlocks(raw.blocks);
  return {
    goalId: text(raw.goalId) ?? "",
    title: text(raw.title) ?? "",
    runState: text(raw.runState) ?? "",
    reason: text(raw.reason),
    waitingOn: strings(raw.waitingOn),
    tokens: integer(raw.tokens) ?? 0,
    run: run
      ? {
          attempt: integer(run.attempt) ?? 0,
          harnessId: text(run.harnessId) ?? "",
          accountId: text(run.accountId) ?? "",
          state: text(run.state) ?? "",
        }
      : null,
    ...(blocks !== undefined ? { blocks } : {}),
  };
}

function orchestrationBacklog(value: unknown): OrchestrationBacklog | null {
  const raw = record(value);
  if (!raw || !Array.isArray(raw.items)) return null;
  const settings = record(raw.settings);
  return {
    items: records(raw.items).flatMap((item) => {
      const itemId = text(item.itemId);
      const state = item.state;
      if (!itemId || (state !== "queued" && state !== "started" && state !== "question")) return [];
      const priority = integer(item.priority);
      return [{
        itemId,
        title: text(item.title) ?? "",
        projectName: text(item.projectName),
        priority: priority !== null && priority >= 0 && priority <= 3 ? priority : 2,
        state,
        reason: text(item.reason),
      }];
    }),
    maxOpen: integer(settings?.maxOpen),
    paused: settings?.paused === true,
    blockedReason: text(raw.blockedReason),
  };
}

function orchestrationDeliveries(value: unknown): OrchestrationDelivery[] | null {
  if (!Array.isArray(value)) return null;
  return records(value).flatMap((item) => {
    const goalId = text(item.goalId);
    if (!goalId) return [];
    return [{
      goalId,
      projectId: text(item.projectId) ?? "",
      title: text(item.title) ?? "",
      state: text(item.state) ?? "",
      reason: text(item.reason),
      target: text(item.target),
      mergedCommit: text(item.mergedCommit),
      prUrl: text(item.prUrl),
      canAnswer: item.canAnswer === true,
      canRetry: item.canRetry === true,
    }];
  });
}

/** The `view` of an `orchestration` answer; null when the answer carries none. */
export function parseOrchestration(value: Record<string, unknown>): OrchestrationView | null {
  const raw = record(value.view);
  if (!raw) return null;
  const core = record(raw.core);
  const usage = record(raw.usage);
  return {
    deliveryModes: Array.isArray(raw.deliveryModes)
      ? records(raw.deliveryModes).flatMap((rule) => {
          const projectId = text(rule.projectId);
          const mode = text(rule.mode);
          return projectId !== null && mode ? [{ projectId, mode }] : [];
        })
      : null,
    deliveries: orchestrationDeliveries(raw.deliveries),
    backlog: orchestrationBacklog(raw.backlog),
    parents: records(raw.parents).map((parent) => ({
      ...orchestrationGoal(parent),
      parts: records(parent.parts).map((part) => ({
        ...orchestrationGoal(part),
        key: text(part.key) ?? "",
        role: text(part.role) ?? "work",
        writeScope: strings(part.writeScope),
      })),
    })),
    harnesses: records(raw.harnesses).map((harness) => ({
      id: text(harness.id) ?? "",
      label: text(harness.label) || (text(harness.id) ?? ""),
      available: harness.available === true,
      unavailableReason: text(harness.unavailableReason),
      steer: harness.steer === true,
      resume: harness.resume === true,
      images: harness.images === true,
      mcp: harness.mcp === true,
      models: strings(harness.models),
    })),
    harnessError: text(raw.harnessError),
    core: {
      core: text(core?.core),
      coreModel: text(core?.coreModel),
      fallback: text(core?.fallback),
      fallbackModel: text(core?.fallbackModel),
      state: core?.state === "running" || core?.state === "fallback" || core?.state === "stopped" ? core.state : "none",
      reason: text(core?.reason),
    },
    limits: records(raw.limits).map((limit) => ({
      harnessId: text(limit.harnessId) ?? "",
      accountId: text(limit.accountId) ?? "",
      maxRunning: integer(limit.maxRunning) ?? 0,
    })),
    bins: records(raw.bins).map((bin) => ({ harnessId: text(bin.harnessId) ?? "", path: text(bin.path) ?? "" })),
    projects: records(raw.projects).map((project) => ({
      projectId: text(project.projectId) ?? "",
      name: text(project.name) ?? "",
      deliveryMode: text(project.deliveryMode),
      deliveryModeSet: text(project.deliveryModeSet),
    })),
    ruleActions: strings(raw.ruleActions),
    rules: records(raw.rules).flatMap((rule) => {
      const decision = rule.decision;
      return decision === "allow" || decision === "ask" || decision === "deny"
        ? [{ projectId: text(rule.projectId) ?? "", action: text(rule.action) ?? "", decision }]
        : [];
    }),
    usage: {
      goalLimit: integer(usage?.goalLimit),
      dayLimit: integer(usage?.dayLimit),
      tokensToday: integer(usage?.tokensToday) ?? 0,
    },
    stoppedAt: text(raw.stoppedAt),
    jobsElsewhere: strings(raw.jobsElsewhere),
  };
}

/** One call to the supervisor host: its JSON answer, or the typed refusal. */
export type SupervisorCallResult =
  | { kind: "ok"; value: Record<string, unknown> }
  | { kind: "error"; code: string; message: string; status: number | null };

/** The wire code of a stale `expectedRevision` (also a state that moved under the request). */
export const REVISION_CONFLICT = "REVISION_CONFLICT";
/** The transport could not reach the supervisor host. */
export const SUPERVISOR_HOST_OFFLINE = "OFFLINE";

/** The designated supervisor host as a surface reaches it. */
export type UnifiedSupervisorClient = {
  readonly request: (envelope: SupervisorEnvelope) => Promise<SupervisorCallResult>;
  readonly conversation: (projectId: string, after: number) => Promise<SupervisorCallResult>;
  readonly memory: () => Promise<SupervisorCallResult>;
  /** `teach` and `forget`, through the memory route where the transport has one. */
  readonly remember: (envelope: SupervisorEnvelope) => Promise<SupervisorCallResult>;
  /** Refetch the snapshot now (after a mutation or a conflict). */
  readonly refresh: () => void;
};

export type SubmitReceipt =
  | { outcome: "admitted" | "awaiting_owner"; goalId: string; revision: number; runState: string; acknowledgment: string; duplicate: boolean }
  | { outcome: "conversational"; reason: string }
  | { outcome: "needs_choice"; missing: string; detail: string }
  | { outcome: "unknown" };

/** An admission outcome (`SubmitOutcome`, tagged by `outcome`; its receipt is snake_case). */
export function parseSubmitReceipt(value: Record<string, unknown>): SubmitReceipt {
  const outcome = value.outcome;
  if (outcome === "admitted" || outcome === "awaiting_owner") {
    const receipt = record(value.receipt);
    const goalId = text(receipt?.goal_id);
    const revision = integer(value.revision);
    if (!goalId || revision === null) return { outcome: "unknown" };
    return {
      outcome,
      goalId,
      revision,
      runState: text(value.runState) ?? "",
      acknowledgment: text(value.acknowledgment) ?? "",
      duplicate: value.duplicate === true,
    };
  }
  if (outcome === "conversational") return { outcome, reason: text(value.reason) ?? "" };
  if (outcome === "needs_choice") return { outcome, missing: text(value.missing) ?? "", detail: text(value.detail) ?? "" };
  return { outcome: "unknown" };
}

export type ConversationMessage = {
  id: number;
  sourceAdapter: string;
  sourceMessageId: string;
  body: string;
  goalId: string;
  admittedRevision: number;
  createdAt: string;
};

export type ConversationPage = { messages: ConversationMessage[]; next: number };

export function parseConversationPage(value: Record<string, unknown>, after: number): ConversationPage {
  const messages = Array.isArray(value.messages)
    ? value.messages.flatMap((item): ConversationMessage[] => {
        const raw = record(item);
        const id = integer(raw?.id);
        if (!raw || id === null) return [];
        return [{
          id,
          sourceAdapter: text(raw.sourceAdapter) ?? "",
          sourceMessageId: text(raw.sourceMessageId) ?? "",
          body: text(raw.body) ?? "",
          goalId: text(raw.goalId) ?? "",
          admittedRevision: integer(raw.admittedRevision) ?? 0,
          createdAt: text(raw.createdAt) ?? "",
        }];
      })
    : [];
  return { messages, next: integer(value.next) ?? after };
}

/** One memory receipt as the owner sees it: its state and the source message it came from. */
export type MemoryReceipt = { state: string; sourceMessageId: string; duplicate: boolean; text: string };

/**
 * The receipt of a `teach` answer (`{action: "teach", memory: {state, sourceMessageId,
 * duplicate}}`), with the taught text the owner sent. Null for any other shape.
 */
export function parseTeachReceipt(value: Record<string, unknown>, taught: string): MemoryReceipt | null {
  const memory = record(value.memory);
  const state = text(memory?.state);
  const sourceMessageId = text(memory?.sourceMessageId);
  if (!memory || !state || !sourceMessageId) return null;
  return { state, sourceMessageId, duplicate: memory.duplicate === true, text: taught };
}
