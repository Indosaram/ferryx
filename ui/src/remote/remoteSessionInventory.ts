/**
 * All-sessions machine inventory.
 *
 * The paired machine's session list (`/api/v1/sessions`, and the same `sessions` object
 * inside every `inventoryInvalidated` boundary on `/api/v1/events`) is the only
 * authoritative list of the sessions that exist there: workspace, worktree (root is the
 * `null` slug), daemon epoch and session id. It carries no activity — `running` only
 * means the PTY is alive, never that an agent is working.
 *
 * Activity is additive and optional. It comes from the published desktop context
 * (`activeContext.tabs[].activityState`, which covers the desktop's current publish
 * only) or from an `agent_state` frame on an attached terminal socket. Everything else
 * stays `activityState: null` and must be rendered as an honest unknown.
 *
 * Identity rules that this module never bends: a session is machine + session id, its
 * daemon epoch is part of that identity, a payload row whose target names another
 * machine is not ours, and an answer that skipped rows is not authoritative enough to
 * prune what the UI already knows.
 */

import { isHubPane } from "../lib/rolePanes";
import { isPaneEnded } from "../lib/paneContinuity";
import type { SessionForeground } from "./sessionLabel";
import { decodePaneContinuity } from "../lib/pairedDaemonContracts";
import type { PaneContinuity } from "../lib/types";

export type SessionActivityState = "working" | "waiting" | "done";

/** How a reported turn ended; only ever set alongside `done`. */
export type SessionActivityOutcome = "done" | "error";

/** What a `waiting` session needs from the user; only ever set alongside `waiting`. */
export type SessionBlockedKind = "permission" | "question" | "auth";

export type SessionActivitySource = "context_tabs" | "agent_state";

export type SessionInventoryCompleteness = "complete" | "partial" | "unknown";

export type RemoteSessionInventoryEntry = {
  /** Earlier ids of this pane seen across restores (`mergeSessionInventory`). */
  readonly replacedIds?: readonly string[];
  readonly machineId: string;
  readonly workspaceId: string;
  readonly worktreeSlug: string | null;
  readonly worktreeLabel: string | null;
  readonly cwd?: string | null;
  readonly sessionId: string;
  readonly daemonEpoch: string | null;
  readonly title: string | null;
  /** The agent conversation's first prompt, one line; absent from older hosts. */
  readonly threadTitle?: string;
  /** The name a person gave the tab that shows the session; absent from older hosts. */
  readonly givenName?: string;
  /** The program in the pane's foreground when it is no agent; absent from older hosts. */
  readonly foreground?: SessionForeground;
  readonly running: boolean;
  readonly agentType: string | null;
  readonly providerSessionId: string | null;
  readonly activityState: SessionActivityState | null;
  /** True when the host explicitly observed `"idle"` (distinct from omitted/unknown activity). */
  readonly explicitIdle?: boolean;
  readonly activitySource?: SessionActivitySource;
  readonly activityObservedAt?: number;
  /** Program outcome of an unacknowledged `done`; dropped when the session is opened. */
  readonly activityOutcome?: SessionActivityOutcome;
  readonly activityKind?: SessionBlockedKind;
  /** The owning daemon's continuity record; absent from older hosts. */
  readonly continuity?: PaneContinuity;
};

export type RemoteSessionInventory = {
  machineId: string;
  revision: string | null;
  completeness: SessionInventoryCompleteness;
  entries: RemoteSessionInventoryEntry[];
  unavailableWorkspaceIds: string[];
  fetchedAt: number;
  /** Rows the machine sent that failed identity/shape validation in this fetch. */
  rejectedRowCount?: number;
};

/** "idle" clears what an earlier observation learned: the turn ended or the agent exited. */
export type SessionActivityObservationState = SessionActivityState | "idle";

export type SessionActivityObservation = {
  sessionId: string;
  state: SessionActivityObservationState;
  /** True only when the wire source explicitly reported `"idle"`, not when activity was omitted. */
  explicitIdle?: boolean;
  source: SessionActivitySource;
  machineId?: string | null;
  daemonEpoch?: string | null;
  agentType?: string | null;
  observedAt?: number;
  outcome?: SessionActivityOutcome | null;
  kind?: SessionBlockedKind | null;
};

export type SessionLookup = {
  workspaceId: string;
  worktreeSlug: string | null;
  worktreePath?: string | null;
  sessionId: string;
  daemonEpoch?: string | null;
  /** Attaching requires a live PTY; set false only to inspect a stopped session's row. */
  requireRunning?: boolean;
};

export type SessionLookupResult = {
  entry: RemoteSessionInventoryEntry;
  /** False when either side lacks a daemon epoch; an unverified epoch is not a match. */
  epochVerified: boolean;
};

type UnknownRecord = Record<string, unknown>;

function record(value: unknown): UnknownRecord | null {
  return value !== null && typeof value === "object" && !Array.isArray(value)
    ? (value as UnknownRecord)
    : null;
}

function text(value: unknown): string | null {
  if (typeof value !== "string") return null;
  const trimmed = value.trim();
  return trimmed.length > 0 ? trimmed : null;
}

function epochText(value: unknown): string | null {
  if (typeof value === "number" && Number.isFinite(value)) return String(value);
  if (typeof value === "string" && value.trim().length > 0) return value.trim();
  return null;
}

function activityState(value: unknown): SessionActivityState | null {
  return value === "working" || value === "waiting" || value === "done" ? value : null;
}

function activityOutcome(value: unknown): SessionActivityOutcome | null {
  return value === "done" || value === "error" ? value : null;
}

function blockedKind(value: unknown): SessionBlockedKind | null {
  return value === "permission" || value === "question" || value === "auth" ? value : null;
}

/**
 * `complete` is the only authoritative wire value. `full` is a legacy synonym used by
 * older fixtures; anything else stays `unknown` and never prunes.
 */
function completenessOf(value: unknown): SessionInventoryCompleteness {
  if (value === "complete" || value === "full") return "complete";
  if (value === "partial") return "partial";
  return "unknown";
}

/**
 * Session identity. The epoch is part of the key wherever the caller knows it, because a
 * daemon handover can reuse a session id for a different terminal.
 */
export function sessionKey(machineId: string, sessionId: string, daemonEpoch?: string | null): string {
  return `${machineId}\u0000${sessionId}\u0000${daemonEpoch ?? ""}`;
}

function identityKey(entry: RemoteSessionInventoryEntry): string {
  return sessionKey(entry.machineId, entry.sessionId);
}

function epochMatches(a: string | null, b: string | null): boolean {
  return a !== null && b !== null && a === b;
}

export function worktreeKey(workspaceId: string, worktreeSlug: string | null, worktreePath?: string | null): string {
  const normalizedPath = worktreeSlug === null ? normalizeRemotePath(worktreePath) : null;
  if (normalizedPath) return `${workspaceId}\u0000path:${normalizedPath}`;
  return `${workspaceId}\u0000${worktreeSlug ?? ""}`;
}

export function normalizeRemotePath(p: string | null | undefined): string | null {
  if (typeof p !== "string") return null;
  const trimmed = p.trim();
  if (!trimmed) return null;

  const isWindowsVerbatim = /^\\\\[.?]\\/.test(trimmed);
  const withoutVerbatim = isWindowsVerbatim
    ? trimmed.replace(/^\\\\\?\\UNC\\/i, "\\\\").replace(/^\\\\[.?]\\/, "")
    : trimmed;
  const isUnc = /^\\\\[^\\/]/.test(withoutVerbatim) || /^\/\/[^/]/.test(withoutVerbatim);
  const isWindowsDrive = /^[a-zA-Z]:(?:[\\/]|$)/.test(withoutVerbatim);
  const isWindows = isWindowsVerbatim || isWindowsDrive || /^\\\\/.test(withoutVerbatim);

  let normalized = withoutVerbatim.replace(/\\/g, "/");
  if (isUnc) {
    normalized = `//${normalized.replace(/^\/+/, "").replace(/\/+/g, "/")}`;
  } else {
    normalized = normalized.replace(/\/+/g, "/");
  }
  if (!normalized) return null;

  if (/^[a-zA-Z]:$/.test(normalized)) {
    normalized = `${normalized}/`;
  } else if (
    normalized.length > 1 &&
    !/^[a-zA-Z]:\/$/.test(normalized) &&
    !(isUnc && /^\/\/[^/]+\/[^/]+\/$/.test(normalized)) &&
    normalized.endsWith("/")
  ) {
    normalized = normalized.slice(0, -1);
  }
  if (isWindows) {
    normalized = normalized.toLowerCase();
  }
  return normalized;
}

export function isAbsoluteRemotePath(p: string | null | undefined): boolean {
  const normalized = normalizeRemotePath(p);
  return (
    normalized !== null &&
    (normalized.startsWith("/") || /^[a-z]:\//.test(normalized))
  );
}

export function isPathWithinWorktree(cwd: string | null | undefined, worktreePath: string | null | undefined): boolean {
  const c = normalizeRemotePath(cwd);
  const w = normalizeRemotePath(worktreePath);
  if (!c || !w) return false;
  if (c === w) return true;
  return w.endsWith("/") ? c.startsWith(w) : c.startsWith(`${w}/`);
}

export function entryMatchesWorktreeScope(
  entry: Pick<RemoteSessionInventoryEntry, "workspaceId" | "worktreeSlug" | "cwd">,
  workspaceId: string,
  worktreeSlug: string | null,
  scope?: { readonly worktreePath?: string | null; readonly repoRoot?: string | null },
): boolean {
  if (entry.workspaceId !== workspaceId) return false;
  const slug = worktreeSlug ?? null;
  if ((entry.worktreeSlug ?? null) !== slug) return false;
  if (slug !== null) return true;
  const targetPath = normalizeRemotePath(scope?.worktreePath);
  if (targetPath) {
    return isAbsoluteRemotePath(entry.cwd) && isPathWithinWorktree(entry.cwd, targetPath);
  }
  const rootPath = normalizeRemotePath(scope?.repoRoot);
  if (rootPath && isAbsoluteRemotePath(entry.cwd)) {
    return isPathWithinWorktree(entry.cwd, rootPath);
  }
  return true;
}

export function emptyInventory(machineId: string): RemoteSessionInventory {
  return {
    machineId,
    revision: null,
    completeness: "unknown",
    entries: [],
    unavailableWorkspaceIds: [],
    fetchedAt: 0,
  };
}

/** Running, or still held by its host: restoring, or ended and retryable. Closed and exited panes are not. */
export function isListedPane(entry: Pick<RemoteSessionInventoryEntry, "running" | "continuity">): boolean {
  return entry.running || entry.continuity?.state === "restoring" || isPaneEnded(entry.continuity);
}

export type ParseSessionsResult =
  | { ok: true; inventory: RemoteSessionInventory }
  | { ok: false; error: string };

/**
 * Worktrees of sessions as the shared layouts place them, by workspace and session. A listing read
 * while a session starts can name no worktree for it, which alone would file it under the main checkout.
 */
const layoutPlaces = new Map<string, string>();
const placeKey = (workspaceId: string, sessionId: string) => `${workspaceId}\u0000${sessionId}`;

/** Notes that the shared layout of a worktree shows `sessionIds`; every listing parsed from now on follows it. */
export function rememberLayoutPlaces(workspaceId: string, worktreeSlug: string | null, sessionIds: readonly string[]): void {
  for (const sessionId of sessionIds) {
    if (worktreeSlug) layoutPlaces.set(placeKey(workspaceId, sessionId), worktreeSlug);
    else layoutPlaces.delete(placeKey(workspaceId, sessionId));
  }
}

/**
 * Parses a `sessions` object into inventory rows. Never throws and never synthesises a
 * row: a row without a resolvable id, workspace, foreign target machine or boolean
 * `running` is rejected and the answer is downgraded, because a fetch that dropped rows
 * must not be mistaken for a machine that no longer has them.
 */
export function parseSessionsPayload(
  machineId: string,
  payload: unknown,
  now: number = Date.now(),
): ParseSessionsResult {
  const body = record(payload);
  if (!body || !Array.isArray(body.sessions)) {
    return { ok: false, error: "invalid sessions payload" };
  }
  const entries: RemoteSessionInventoryEntry[] = [];
  const seen = new Set<string>();
  let rejected = 0;
  for (const raw of body.sessions) {
    const row = record(raw);
    if (!row) {
      rejected += 1;
      continue;
    }
    const target = record(row.target);
    const sessionId = text(target?.sessionId ?? target?.session_id) ?? text(row.sessionId ?? row.session_id);
    const workspaceId = text(row.workspaceId ?? row.workspace_id);
    const targetMachineId = text(target?.machineId ?? target?.machine_id);
    if (!sessionId || !workspaceId) {
      rejected += 1;
      continue;
    }
    if (targetMachineId && targetMachineId !== machineId) {
      rejected += 1;
      continue;
    }
    if (typeof row.running !== "boolean") {
      rejected += 1;
      continue;
    }
    // A host built before the supervisor's panes left its listings still names them; never shown.
    if (isHubPane(row.rolePane)) continue;
    const daemonEpoch =
      epochText(target?.daemonEpoch ?? target?.daemon_epoch) ??
      epochText(row.daemonEpoch ?? row.daemon_epoch);
    const key = sessionKey(machineId, sessionId, daemonEpoch);
    if (seen.has(key)) {
      rejected += 1;
      continue;
    }
    seen.add(key);
    const worktree = record(row.worktree);
    const worktreeSlug = text(worktree?.slug) ?? layoutPlaces.get(placeKey(workspaceId, sessionId)) ?? null;
    const cwd = text(row.cwd);
    const threadTitle = text(row.threadTitle);
    const givenName = text(row.tabName);
    const foregroundRow = record(row.foreground);
    const foregroundName = text(foregroundRow?.name);
    entries.push({
      machineId,
      workspaceId,
      worktreeSlug,
      worktreeLabel: worktreeSlug,
      ...(cwd ? { cwd } : {}),
      sessionId,
      daemonEpoch,
      title: text(row.title),
      ...(threadTitle ? { threadTitle } : {}),
      ...(givenName ? { givenName } : {}),
      ...(foregroundName ? { foreground: { name: foregroundName, shell: foregroundRow?.shell === true } } : {}),
      running: row.running,
      agentType: text(row.agentType ?? row.agent_type),
      providerSessionId: text(record(row.providerSession ?? row.provider_session)?.id),
      activityState: null,
      ...decodePaneContinuity(row.continuity),
    });
  }
  const unavailable = Array.isArray(body.unavailableWorkspaceIds)
    ? body.unavailableWorkspaceIds.map(text).filter((id): id is string => id !== null)
    : [];
  const declared = completenessOf(body.completeness);
  return {
    ok: true,
    inventory: {
      machineId,
      revision: epochText(body.revision),
      completeness: rejected > 0 && declared === "complete" ? "partial" : declared,
      entries,
      unavailableWorkspaceIds: unavailable,
      fetchedAt: now,
      ...(rejected > 0 ? { rejectedRowCount: rejected } : {}),
    },
  };
}

/**
 * Merges a fresh fetch into the inventory the UI already holds.
 *
 * A `complete` fetch is authoritative for the workspaces it covers, so rows it did not
 * see are dropped — except rows of workspaces it declared unavailable, which it never
 * scanned. A `partial`/`unknown` fetch never removes a row: absence in a partial answer
 * is not evidence that a session is gone. Activity is carried forward only when the
 * machine, session id **and** daemon epoch all still agree, so a reused session id after
 * a handover cannot inherit the previous terminal's state.
 */
export function mergeSessionInventory(
  previous: RemoteSessionInventory | null,
  incoming: RemoteSessionInventory,
): RemoteSessionInventory {
  if (!previous) return incoming;
  if (previous.machineId !== incoming.machineId) return incoming;

  const learned = new Map<string, RemoteSessionInventoryEntry>();
  for (const entry of previous.entries) {
    if (entry.activityState || entry.explicitIdle) learned.set(identityKey(entry), entry);
  }

  const incomingKeys = new Set(incoming.entries.map(identityKey));
  const unavailable = new Set(incoming.unavailableWorkspaceIds);
  const authoritative = incoming.completeness === "complete";

  const entries: RemoteSessionInventoryEntry[] = incoming.entries.map((entry) => {
    const before = learned.get(identityKey(entry));
    // An exited terminal runs no agent: what was learned about its turn ends with it.
    if (!entry.running || (!before?.activityState && !before?.explicitIdle) || !epochMatches(before.daemonEpoch, entry.daemonEpoch)) return entry;
    return {
      ...entry,
      activityState: before.activityState,
      ...(before.explicitIdle ? { explicitIdle: true } : {}),
      ...(before.activitySource ? { activitySource: before.activitySource } : {}),
      ...(before.activityObservedAt !== undefined ? { activityObservedAt: before.activityObservedAt } : {}),
      ...(before.activityOutcome ? { activityOutcome: before.activityOutcome } : {}),
      ...(before.activityKind ? { activityKind: before.activityKind } : {}),
    };
  });

  for (const entry of previous.entries) {
    const key = identityKey(entry);
    if (incomingKeys.has(key)) continue;
    if (!authoritative || unavailable.has(entry.workspaceId)) entries.push(entry);
  }

  /* One row per machine + session id. A retained previous row whose epoch the machine has
     since replaced is stale, so the incoming row wins. */
  const bySession = new Map<string, RemoteSessionInventoryEntry>();
  for (const entry of entries) {
    const key = identityKey(entry);
    const existing = bySession.get(key);
    if (!existing) {
      bySession.set(key, entry);
      continue;
    }
    const existingFromAnswer = incomingKeys.has(identityKey(existing));
    const candidateFromAnswer = incomingKeys.has(key) && !existingFromAnswer;
    if (candidateFromAnswer) bySession.set(key, entry);
  }
  // Every id a row is known to have replaced, carried across restores. A replaced row never
  // stays beside its replacement, even when a partial answer omits it.
  const prevReplacedIndex = new Map<string, string[]>();
  for (const before of previous.entries) {
    const hasReplaced = before.replacedIds !== undefined && before.replacedIds.length > 0;
    const recoveredFrom = before.continuity?.recoveredFrom;
    if (!hasReplaced && !recoveredFrom) continue;
    let bucket = prevReplacedIndex.get(before.sessionId);
    if (!bucket) {
      bucket = [];
      prevReplacedIndex.set(before.sessionId, bucket);
    }
    if (hasReplaced) {
      for (const id of before.replacedIds!) bucket.push(id);
    }
    if (recoveredFrom) bucket.push(recoveredFrom);
  }
  const replacedBy = (entry: RemoteSessionInventoryEntry): string[] => {
    const from = entry.continuity?.recoveredFrom;
    const ownKnown = prevReplacedIndex.get(entry.sessionId);
    const fromKnown = from && from !== entry.sessionId ? prevReplacedIndex.get(from) : undefined;
    if (!from && !ownKnown && !fromKnown) return [];
    const seen = new Set<string>();
    if (from && from !== entry.sessionId) seen.add(from);
    if (ownKnown) {
      for (const id of ownKnown) {
        if (id !== entry.sessionId) seen.add(id);
      }
    }
    if (fromKnown) {
      for (const id of fromKnown) {
        if (id !== entry.sessionId) seen.add(id);
      }
    }
    return seen.size > 0 ? [...seen] : [];
  };
  const named = [...bySession.values()].map((entry) => {
    const replacedIds = replacedBy(entry);
    return replacedIds.length > 0 ? { ...entry, replacedIds } : entry;
  });
  const gone = new Set(named.flatMap((entry) => entry.replacedIds ?? []));
  const mergedEntries = named.filter((entry) => !gone.has(entry.sessionId));

  return {
    machineId: incoming.machineId,
    revision: incoming.revision ?? previous.revision,
    completeness: incoming.completeness,
    entries: mergedEntries,
    unavailableWorkspaceIds: incoming.unavailableWorkspaceIds,
    fetchedAt: incoming.fetchedAt,
    ...(incoming.rejectedRowCount ? { rejectedRowCount: incoming.rejectedRowCount } : {}),
  };
}

export type InventoryEvent =
  | { kind: "inventory"; inventory: RemoteSessionInventory; sequence: string | null; reason: string | null }
  | { kind: "partial"; sequence: string | null; error: string | null }
  | { kind: "ignored"; type: string | null };

/** Whether an owner event says that a session began or ended, or got another tab name; it carries no list, so one is read. */
export function changesSessionList(type: string | null): boolean {
  return type === "sessionStarted" || type === "sessionExited" || type === "workspaceLayoutChanged";
}

/**
 * Decodes one `/api/v1/events` frame. The socket sends a full `inventoryInvalidated`
 * boundary on subscribe and on every change; when the boundary itself was too large the
 * server degrades it to `{completeness:"partial"}` with no rows, which callers answer by
 * keeping the inventory they already have.
 */
export function parseInventoryEvent(
  machineId: string,
  raw: unknown,
  now: number = Date.now(),
): InventoryEvent {
  let value: unknown = raw;
  if (typeof raw === "string") {
    try {
      value = JSON.parse(raw);
    } catch {
      return { kind: "ignored", type: null };
    }
  }
  const event = record(value);
  if (!event) return { kind: "ignored", type: null };
  const type = text(event.type);
  if (type !== "inventoryInvalidated") return { kind: "ignored", type };
  const sequence = epochText(event.sequence);
  const reason = text(event.reason);
  const payload = record(event.payload);
  if (!payload) return { kind: "partial", sequence, error: null };
  const sessions = parseSessionsPayload(machineId, payload.sessions, now);
  if (!sessions.ok) {
    return { kind: "partial", sequence, error: text(payload.error) };
  }
  const declaredPartial = completenessOf(payload.completeness) === "partial";
  const entries = sessions.inventory.entries.length > 0
    ? applyWorktreeLabels(sessions.inventory.entries, payload.projects)
    : sessions.inventory.entries;
  return {
    kind: "inventory",
    sequence,
    reason,
    inventory: {
      ...sessions.inventory,
      completeness: declaredPartial ? "partial" : sessions.inventory.completeness,
      entries,
    },
  };
}

/**
 * Enriches rows with the human worktree label the project catalog publishes (branch
 * name, with only the worktree slug as fallback). Unknown slugs keep their slug.
 */
export function applyWorktreeLabels(
  entries: RemoteSessionInventoryEntry[],
  projects: unknown,
): RemoteSessionInventoryEntry[] {
  const catalog = record(projects);
  if (!catalog || !Array.isArray(catalog.projects)) return entries;
  const labels = new Map<string, string>();
  for (const raw of catalog.projects) {
    const project = record(raw);
    const workspaceId = text(project?.workspaceId ?? project?.workspace_id);
    if (!project || !workspaceId) continue;
    const worktrees = Array.isArray(project.worktrees) ? project.worktrees : [];
    for (const rawWorktree of worktrees) {
      const worktree = record(rawWorktree);
      if (!worktree) continue;
      const identity = record(worktree.identity);
      const slug = text(identity?.slug);
      if (!slug) continue;
      const branch = text(worktree.branch)?.replace(/^refs\/heads\//, "") ?? null;
      labels.set(worktreeKey(workspaceId, slug), branch ?? slug);
    }
  }
  if (labels.size === 0) return entries;
  return entries.map((entry) => {
    const label = labels.get(worktreeKey(entry.workspaceId, entry.worktreeSlug));
    return label && label !== entry.worktreeLabel ? { ...entry, worktreeLabel: label } : entry;
  });
}

function basenameOf(value: string | null): string | null {
  if (!value) return null;
  const trimmed = value.replace(/[\\/]+$/, "");
  const parts = trimmed.split(/[\\/]/);
  const last = parts[parts.length - 1];
  return last && last.trim().length > 0 ? last : null;
}

/**
 * Human workspace label for a project: repository basename, or the repository name
 * carried by the git remote. Never the absolute repo root, so remote clients cannot
 * leak machine paths into the UI.
 */
export function workspaceLabelsFromCatalog(projects: unknown): Map<string, string> {
  const labels = new Map<string, string>();
  const catalog = record(projects);
  if (!catalog || !Array.isArray(catalog.projects)) return labels;
  for (const raw of catalog.projects) {
    const project = record(raw);
    const workspaceId = text(project?.workspaceId ?? project?.workspace_id);
    if (!project || !workspaceId) continue;
    const fromRoot = basenameOf(text(project.repoRoot ?? project.repo_root));
    const remote = text(project.gitRemote ?? project.git_remote);
    const fromRemote = remote ? basenameOf(remote.replace(/\.git$/, "")) : null;
    const label = fromRoot ?? fromRemote;
    if (label) labels.set(workspaceId, label);
  }
  return labels;
}

/**
 * Extracts activity observations from published desktop context tabs. A tab needs a session id;
 * one without a state reports its session idle. The desktop publishes just its focused
 * workspace, so a session missing from the tabs means "not published", never "not working".
 */
export function observationsFromContextTabs(
  tabs: unknown,
  now: number = Date.now(),
): SessionActivityObservation[] {
  if (!Array.isArray(tabs)) return [];
  const observations: SessionActivityObservation[] = [];
  for (const raw of tabs) {
    const tab = record(raw);
    if (!tab) continue;
    const sessionId = text(tab.sessionId ?? tab.session_id);
    // A published tab speaks for its session: one without a state is idle now, which clears a
    // "working" learned earlier. Tabs the desktop did not publish say nothing.
    const rawState = tab.activityState ?? tab.activity_state ?? tab.state;
    const state = activityState(rawState) ?? "idle";
    const explicitIdle = state === "idle" && rawState === "idle";
    if (!sessionId) continue;
    observations.push({
      sessionId,
      state,
      ...(explicitIdle ? { explicitIdle: true } : {}),
      source: "context_tabs",
      machineId: text(tab.machineId ?? tab.machine_id),
      daemonEpoch: epochText(tab.daemonEpoch ?? tab.daemon_epoch),
      agentType: text(tab.agentType ?? tab.agent_type),
      observedAt: now,
    });
  }
  return observations;
}

/**
 * Applies activity observations to inventory rows, matching the same identity the
 * observation was published for. An observation whose epoch or machine disagrees with
 * the row it would touch is dropped rather than written onto a different terminal, and
 * an observation without a matching row is ignored rather than creating a session the
 * machine never reported.
 */
export function applySessionActivity(
  inventory: RemoteSessionInventory | null,
  observations: readonly SessionActivityObservation[],
  now: number = Date.now(),
): RemoteSessionInventory | null {
  if (!inventory || observations.length === 0) return inventory;
  let changed = false;
  // A session id may appear on two daemon epochs in one answer (parse keeps both). An
  // observation that names no epoch cannot say which terminal it describes, so it is
  // dropped for such ids instead of landing on every row that shares the id.
  const rowsPerSession = new Map<string, number>();
  for (const entry of inventory.entries) {
    const key = sessionKey(entry.machineId, entry.sessionId);
    rowsPerSession.set(key, (rowsPerSession.get(key) ?? 0) + 1);
  }
  const entries = inventory.entries.map((entry) => {
    const ambiguous = (rowsPerSession.get(sessionKey(entry.machineId, entry.sessionId)) ?? 0) > 1;
    let matched: SessionActivityObservation | null = null;
    for (const observation of observations) {
      if (observation.sessionId !== entry.sessionId) continue;
      if (observation.machineId && observation.machineId !== entry.machineId) continue;
      if (ambiguous && !observation.daemonEpoch) continue;
      if (observation.daemonEpoch && !epochMatches(observation.daemonEpoch, entry.daemonEpoch)) continue;
      matched = observation;
      break;
    }
    if (!matched) return entry;
    if (matched.state === "idle") {
      const nextExplicitIdle = matched.explicitIdle === true ? true : undefined;
      if (!entry.activityState && entry.explicitIdle === nextExplicitIdle) return entry;
      changed = true;
      const {
        activityState: _state, explicitIdle: _explicitIdle, activitySource: _source, activityObservedAt: _at,
        activityOutcome: _outcome, activityKind: _kind, ...idle
      } = entry;
      return {
        ...idle,
        activityState: null,
        ...(nextExplicitIdle ? { explicitIdle: true } : {}),
      };
    }
    const agentType = matched.agentType ?? entry.agentType;
    const outcome = matched.state === "done" ? matched.outcome ?? undefined : undefined;
    const kind = matched.state === "waiting" ? matched.kind ?? undefined : undefined;
    const same =
      entry.activityState === matched.state &&
      entry.explicitIdle === undefined &&
      (entry.activitySource ?? null) === matched.source &&
      (entry.agentType ?? null) === (agentType ?? null) &&
      entry.activityOutcome === outcome &&
      entry.activityKind === kind;
    if (same) return entry;
    changed = true;
    const { explicitIdle: _explicitIdle, activityOutcome: _outcome, activityKind: _kind, ...rest } = entry;
    return {
      ...rest,
      agentType,
      activityState: matched.state,
      activitySource: matched.source,
      activityObservedAt: matched.observedAt ?? now,
      ...(outcome ? { activityOutcome: outcome } : {}),
      ...(kind ? { activityKind: kind } : {}),
    };
  });
  return changed ? { ...inventory, entries } : inventory;
}

/**
 * Drops the program outcome of one session's completion: the user opened it, so the done/error
 * mark has been read. Returns the same inventory when nothing changed.
 */
export function acknowledgeSessionOutcome(
  inventory: RemoteSessionInventory | null,
  sessionId: string,
): RemoteSessionInventory | null {
  if (!inventory || !inventory.entries.some((entry) => entry.sessionId === sessionId && entry.activityOutcome)) {
    return inventory;
  }
  return {
    ...inventory,
    entries: inventory.entries.map((entry) => {
      if (entry.sessionId !== sessionId || !entry.activityOutcome) return entry;
      const { activityOutcome: _outcome, ...rest } = entry;
      return rest;
    }),
  };
}

export type MachineAgentStateFrame = {
  machineId: string | null;
  sessionId: string;
  daemonEpoch: string | null;
  state: SessionActivityObservationState;
  /** True only when the wire frame explicitly reported `state: "idle"` (not `"exited"`). */
  explicitIdle?: boolean;
  agent: string | null;
  /** Present only when the frame carried them (absent on older daemons). */
  stateSource?: "protocol";
  outcome?: SessionActivityOutcome;
  kind?: SessionBlockedKind;
};

/**
 * The state in a `panel.session` frame of the machine events socket. A chat with no terminal
 * attached learns its agent's state only here. Its host id is not the account's machine id, so
 * the frame names no machine: the socket it came from does. `unknown` is a screen the host could
 * not judge and says nothing, except when the agent has left the pane.
 */
function panelSessionActivity(frame: Record<string, unknown>): MachineAgentStateFrame | null {
  const sessionId = text(frame.sessionId);
  const left = frame.agentPresent === false;
  const state =
    frame.state === "working" ? "working"
    : frame.state === "blocked" ? "waiting"
    : frame.state === "idle" || (frame.state === "unknown" && left) ? "idle"
    : null;
  if (!sessionId || !state) return null;
  const kind = blockedKind(frame.kind);
  return {
    machineId: null,
    sessionId,
    daemonEpoch: null,
    state,
    ...(frame.state === "idle" ? { explicitIdle: true } : {}),
    agent: null,
    ...(state === "waiting" && kind ? { kind } : {}),
  };
}

/**
 * Decodes an `agent_state` control frame from an attached terminal socket. Frames are
 * only accepted for the three known states, so an unfamiliar vocabulary stays
 * unreported instead of being guessed at.
 *
 * A frame that carries `stateSource`, `outcome` or `kind` speaks the daemon's own words:
 * `blocked` reads as `waiting`, and `idle` reads as `done` only when it names an outcome (a
 * bare idle reports nothing). Frames without those fields decode exactly as before.
 */
export function parseMachineAgentStateFrame(raw: unknown): MachineAgentStateFrame | null {
  let value: unknown = raw;
  if (typeof raw === "string") {
    try {
      value = JSON.parse(raw);
    } catch {
      return null;
    }
  }
  const frame = record(value);
  if (frame?.type === "panel.session") return panelSessionActivity(frame);
  if (!frame || frame.type !== "agent_state") return null;
  const target = record(frame.target);
  const sessionId = text(target?.sessionId ?? target?.session_id);
  const stateSource = frame.stateSource === "protocol" ? "protocol" : null;
  const outcome = activityOutcome(frame.outcome);
  const kind = blockedKind(frame.kind);
  const marked = stateSource !== null || outcome !== null || kind !== null;
  const state =
    activityState(frame.state) ??
    (marked && frame.state === "blocked" ? "waiting" : marked && frame.state === "idle" && outcome ? "done" : null) ??
    // A bare idle, or the agent/session exiting, ends the turn: it clears a learned "working".
    (frame.state === "idle" || frame.state === "exited" || frame.state === "exit" ? "idle" : null);
  if (!sessionId || !state) return null;
  return {
    machineId: text(target?.machineId ?? target?.machine_id),
    sessionId,
    daemonEpoch: epochText(target?.daemonEpoch ?? target?.daemon_epoch),
    state,
    ...(state === "idle" && frame.state === "idle" ? { explicitIdle: true } : {}),
    agent: text(frame.agent),
    ...(stateSource ? { stateSource } : {}),
    ...(state === "done" && outcome ? { outcome } : {}),
    ...(state === "waiting" && kind ? { kind } : {}),
  };
}

/**
 * Exact-match lookup for attaching to a session that already exists.
 *
 * Returns `null` — never a neighbouring session — when the id is unknown, when the
 * workspace/worktree does not match, when both sides know a daemon epoch and they
 * disagree, or when the row is stopped (unless the caller only wants to inspect it).
 * Callers must treat `null` as "cannot attach" and must not fall back to a spawn: only an
 * explicit new-terminal request may create a session.
 */
export function selectInventorySession(
  inventory: RemoteSessionInventory | null,
  lookup: SessionLookup,
): SessionLookupResult | null {
  if (!inventory) return null;
  const expectedSlug = lookup.worktreeSlug ?? null;
  const expectedPath = expectedSlug === null ? normalizeRemotePath(lookup.worktreePath) : null;
  const requireRunning = lookup.requireRunning !== false;
  for (const entry of inventory.entries) {
    if (entry.sessionId !== lookup.sessionId) continue;
    if (entry.workspaceId !== lookup.workspaceId) continue;
    if ((entry.worktreeSlug ?? null) !== expectedSlug) continue;
    if (
      expectedPath &&
      entry.cwd &&
      (!isAbsoluteRemotePath(entry.cwd) || !isPathWithinWorktree(entry.cwd, expectedPath))
    ) {
      continue;
    }
    if (requireRunning && !entry.running) continue;
    if (lookup.daemonEpoch && entry.daemonEpoch && lookup.daemonEpoch !== entry.daemonEpoch) continue;
    return {
      entry,
      epochVerified: Boolean(
        lookup.daemonEpoch && entry.daemonEpoch && lookup.daemonEpoch === entry.daemonEpoch,
      ),
    };
  }
  return null;
}

/**
 * Deterministic attach target for a worktree row that carries no session id. Earlier
 * preferences win, then the lowest session id, so repeated polls always resolve to the
 * same live session. Stopped rows are never returned: attaching to them would type into
 * a dead PTY.
 */
export function preferredSessionForWorktree(
  inventory: RemoteSessionInventory | null,
  workspaceId: string,
  worktreeSlug: string | null,
  preferred: readonly (string | null | undefined)[] = [],
  scope?: { readonly worktreePath?: string | null; readonly repoRoot?: string | null },
): RemoteSessionInventoryEntry | null {
  const rows = inventorySessionsFor(inventory, workspaceId, worktreeSlug, scope).filter((row) => row.running);
  if (rows.length === 0) return null;
  for (const candidate of preferred) {
    if (!candidate) continue;
    const match = rows.find((row) => row.sessionId === candidate);
    if (match) return match;
  }
  return rows[0] ?? null;
}

export function inventorySessionsFor(
  inventory: RemoteSessionInventory | null,
  workspaceId: string,
  worktreeSlug: string | null,
  scope?: { readonly worktreePath?: string | null; readonly repoRoot?: string | null },
): RemoteSessionInventoryEntry[] {
  if (!inventory) return [];
  return inventory.entries
    .filter((entry) => entryMatchesWorktreeScope(entry, workspaceId, worktreeSlug, scope))
    .sort((a, b) => (a.sessionId < b.sessionId ? -1 : a.sessionId > b.sessionId ? 1 : 0));
}

export type InventoryActivityLabel = {
  state: SessionActivityState | null;
  detail: "working" | "waiting" | "done" | "running" | "stopped";
  source: SessionActivitySource | "machine";
};

/**
 * Display label for one row: `running` is reported as `running`, never as `working`, so
 * an idle live shell cannot look like an agent making progress.
 */
export function inventoryActivityLabel(entry: RemoteSessionInventoryEntry): InventoryActivityLabel {
  if (entry.activityState) {
    return {
      state: entry.activityState,
      detail: entry.activityState,
      source: entry.activitySource ?? "machine",
    };
  }
  return {
    state: null,
    detail: entry.running ? "running" : "stopped",
    source: "machine",
  };
}
