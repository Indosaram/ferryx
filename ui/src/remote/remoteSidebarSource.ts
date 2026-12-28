// One machine's sidebar as its desktop draws it: the model the desktop published, or, when the
// desktop has not published one (or predates the route), the same model rebuilt with the shared
// builder from the machine's project inventory.
import { buildSidebarModel, worktreeActivityKey, type SidebarModel } from "../components/sidebar/sidebarModel";
import { applyOwnerOrder } from "../components/sidebar/ownerOrder";
import { isLaneLifecycleModel } from "../lib/sidebarPersistence";
import type { RegisteredProject } from "../lib/tauri";
import type { AgentState, Worktree } from "../lib/types";
import { decodeWorkspaceView } from "../lib/workspaceView";
import { wireWorktreeKey } from "../state/layoutSync";
import { AGENT_STATES, PUBLISHED_ATTENTION_ROWS_CAP, sidebarSessionSignals } from "../components/sidebar/sidebarSessionSignals";
import { isSidebarSyncStatus } from "../components/sidebar/sidebarSyncStatus";
import type { SupervisorFetch, SupervisorHttpResponse } from "./remoteSupervisor";
import { applyLaneLifecycleModel } from "./supervisorPanel/panelModel";

/** Same adapter as the supervisor feed: the device token is already bound, callers pass a path. */
export type SidebarFetch = SupervisorFetch;

export type RemoteSidebarResult =
  | { kind: "ok"; model: SidebarModel }
  | { kind: "error"; code: string; message: string };

export const SIDEBAR_OFFLINE = "OFFLINE";

class SidebarRequestError extends Error {
  readonly code: string;
  constructor(code: string, message: string) {
    super(message);
    this.name = "SidebarRequestError";
    this.code = code;
  }
}

type Answer = { readonly status: number; readonly data: unknown };
type UnknownRecord = Record<string, unknown>;

const objectOf = (value: unknown): UnknownRecord | null =>
  value !== null && typeof value === "object" && !Array.isArray(value) ? (value as UnknownRecord) : null;
const textOf = (value: unknown): string | null => (typeof value === "string" && value.trim() ? value : null);
const ok = (answer: Answer) => answer.status >= 200 && answer.status < 300;

function decode(body: SupervisorHttpResponse["body"]): unknown {
  try {
    return JSON.parse(typeof body === "string" ? body : new TextDecoder().decode(body));
  } catch (err) {
    if (err instanceof SyntaxError) return null;
    throw err;
  }
}

async function request(fetchLike: SidebarFetch, path: string): Promise<Answer> {
  let res: SupervisorHttpResponse;
  try {
    res = await fetchLike(path);
  } catch (err) {
    throw new SidebarRequestError(SIDEBAR_OFFLINE, err instanceof Error ? err.message : String(err));
  }
  return { status: res.status, data: decode(res.body) };
}

async function requireOk(fetchLike: SidebarFetch, path: string): Promise<UnknownRecord> {
  const answer = await request(fetchLike, path);
  const data = objectOf(answer.data);
  if (!ok(answer) || !data) throw new SidebarRequestError("HTTP_ERROR", `Sidebar inventory request failed (${answer.status})`);
  return data;
}

const isString = (value: unknown): value is string => typeof value === "string";
const isNullableString = (value: unknown) => value === null || isString(value);
const isStringList = (value: unknown) => Array.isArray(value) && value.every(isString);
const MEMBER_KINDS: readonly unknown[] = ["local", "ssh", "paired"];
const STATUS_KINDS: readonly unknown[] = ["online", "offline", "checking", "relay", "failure"];
const HOST_PLATFORMS: readonly unknown[] = [undefined, null, "macos", "linux", "windows", "unknown"];
const HOST_CONNECTIVITY: readonly unknown[] = [undefined, null, "online", "offline", "checking", "ssh"];

function isMemberNode(value: unknown): boolean {
  const m = objectOf(value);
  return m !== null && isString(m.workspaceId) && MEMBER_KINDS.includes(m.kind) && isNullableString(m.machineId);
}

function isWorktreeNode(value: unknown): boolean {
  const w = objectOf(value);
  return w !== null && isString(w.key) && isString(w.workspaceId) && isString(w.path) && isNullableString(w.worktreeSlug) &&
    isString(w.label) && isNullableString(w.hostLabel) && typeof w.stale === "boolean" && isNullableString(w.listingFailure) &&
    HOST_PLATFORMS.includes(w.hostPlatform) && HOST_CONNECTIVITY.includes(w.hostConnectivity) &&
    (w.machineKey === undefined || isString(w.machineKey)) && (w.root === undefined || typeof w.root === "boolean");
}

function isProjectNode(value: unknown): boolean {
  const p = objectOf(value);
  if (!p) return false;
  const status = p.status === null ? null : objectOf(p.status);
  return isString(p.groupId) && isString(p.label) && isNullableString(p.hostLabel) && isString(p.primaryWorkspaceId) &&
    (p.owner === undefined || isNullableString(p.owner)) &&
    (p.status === null || (status !== null && STATUS_KINDS.includes(status.kind) && isString(status.label))) &&
    Array.isArray(p.members) && p.members.every(isMemberNode) && isStringList(p.filterLabels) &&
    Array.isArray(p.worktrees) && p.worktrees.every(isWorktreeNode) && isNullableString(p.worktreesEmptyHint);
}

const isFlagRecord = (value: unknown) => {
  const r = objectOf(value);
  return r !== null && Object.values(r).every((flag) => typeof flag === "boolean");
};
const isAgentStateRecord = (value: unknown) => {
  const r = objectOf(value);
  return r !== null && Object.values(r).every((state) => AGENT_STATES.includes(state as AgentState));
};

const ACTIVITY_COUNTS = ["workingCount", "waitingCount", "doneCount", "runningCount"] as const;
const ACTIVITY_FLAGS = ["hasWorking", "hasWaiting", "hasDone", "hasUnread"] as const;

function isActivitySummary(value: unknown): boolean {
  const a = objectOf(value);
  if (a === null || !ACTIVITY_COUNTS.every((field) => typeof a[field] === "number") ||
    !ACTIVITY_FLAGS.every((field) => typeof a[field] === "boolean")) return false;
  // Failure counts arrived after schemaVersion 1 shipped: a legacy summary without them stays valid.
  if (!isOptional(a.failedCount, isFiniteNumber) || !isOptional(a.hasFailed, (flag) => typeof flag === "boolean")
    || !isOptional(a.hasStale, (flag) => typeof flag === "boolean")) return false;
  return (a.agentType === undefined || isString(a.agentType)) &&
    (a.outcome === undefined || a.outcome === "done" || a.outcome === "error");
}

const isActivityRecord = (value: unknown) => {
  const r = objectOf(value);
  return r !== null && Object.values(r).every(isActivitySummary);
};

function isSessionSignals(value: unknown): boolean {
  const s = objectOf(value);
  return s !== null && isFlagRecord(s.unreadWorktreePaths) && isAgentStateRecord(s.agentStateByPath) &&
    (s.activityByWorktreePath === undefined || isActivityRecord(s.activityByWorktreePath)) &&
    (s.activityByWorktreeKey === undefined || isActivityRecord(s.activityByWorktreeKey)) &&
    (s.unreadWorktreeKeys === undefined || isFlagRecord(s.unreadWorktreeKeys)) &&
    (s.attentionRows === undefined ||
      (Array.isArray(s.attentionRows) && s.attentionRows.length <= PUBLISHED_ATTENTION_ROWS_CAP && s.attentionRows.every(isAttentionRow)));
}

const isOptional = (value: unknown, check: (value: unknown) => boolean) => value === undefined || check(value);
const isFiniteNumber = (value: unknown) => typeof value === "number" && Number.isFinite(value);

/** One published desktop Inbox row (AttentionRow). */
function isAttentionRow(value: unknown): boolean {
  const r = objectOf(value);
  return r !== null && isString(r.id) && isFiniteNumber(r.revision) && isString(r.workspaceId) && isString(r.sessionId) &&
    (r.state === "needs-you" || r.state === "done") && isString(r.who) &&
    isOptional(r.location, isString) && isOptional(r.text, isString) && isOptional(r.at, isFiniteNumber) &&
    isOptional(r.supervisorLabel, isString) && isOptional(r.backendSessionId, isString) &&
    isOptional(r.kind, (kind) => kind === "permission" || kind === "question" || kind === "auth") &&
    isOptional(r.worktreeSlug, isNullableString);
}

/** Structural guard for the wire model: one malformed node rejects the whole snapshot. */
function isSidebarModel(value: unknown): value is SidebarModel {
  const m = objectOf(value);
  return m !== null && m.schemaVersion === 1 && typeof m.revision === "number" && isString(m.generatedAt) &&
    (m.source === "desktop" || m.source === "inventory") && isStringList(m.collapsedGroupIds) &&
    typeof m.advancedFeatures === "boolean" && (m.emptyState === null || m.emptyState === "noProjects") &&
    (m.showWorktrees === undefined || typeof m.showWorktrees === "boolean") &&
    (m.syncStatus === undefined || isSidebarSyncStatus(m.syncStatus)) &&
    Array.isArray(m.projects) && m.projects.every(isProjectNode) &&
    // Optional: snapshots from desktops older than this field still parse.
    (m.signals === undefined || isSessionSignals(m.signals));
}

function projectOf(raw: unknown): { project: RegisteredProject; ready: boolean } | null {
  const p = objectOf(raw);
  const workspaceId = textOf(p?.workspaceId);
  const repoRoot = textOf(p?.repoRoot);
  if (!p || !workspaceId || !repoRoot) return null;
  return {
    project: {
      workspaceId, repoRoot, gitRoot: textOf(p.gitRoot), gitCommonDir: textOf(p.gitCommonDir),
      gitRemote: textOf(p.gitRemote), gitBranch: textOf(p.gitBranch), gitHead: textOf(p.gitHead),
    },
    ready: p.availability === "ready",
  };
}

function worktreeOf(raw: unknown): Worktree | null {
  const w = objectOf(raw);
  const path = textOf(w?.path);
  if (!w || !path) return null;
  const identity = objectOf(w.identity);
  const wsId = textOf(identity?.wsId);
  const slug = textOf(identity?.slug);
  // Local rows carry no owner, exactly like the desktop's own listing, so row keys match it.
  return {
    path, head: textOf(w.head) ?? "", branch: textOf(w.branch), bare: w.bare === true, detached: w.detached === true,
    locked: textOf(w.locked), prunable: textOf(w.prunable), identity: wsId && slug ? { wsId, slug } : null,
  };
}

/** SSH projects live only in the gateway's workspace state; it names the folder, never the path. */
function sshProjectsOf(state: unknown, known: ReadonlySet<string>): RegisteredProject[] {
  const list = objectOf(state)?.projects;
  return (Array.isArray(list) ? list : []).flatMap((raw): RegisteredProject[] => {
    const p = objectOf(raw);
    const workspaceId = textOf(p?.workspaceId);
    if (!p || !workspaceId?.startsWith("ssh:") || known.has(workspaceId)) return [];
    const worktrees = Array.isArray(p.worktrees) ? p.worktrees : [];
    const folder = (textOf(objectOf(worktrees[0])?.worktreeLabel) ?? "").split(/[\\/]/).filter(Boolean).at(-1) ?? workspaceId;
    const hostLabel = textOf(p.hostLabel)?.trim() ?? null;
    return [{ workspaceId, repoRoot: folder, target: { kind: "ssh", hostId: hostLabel ?? "SSH" }, ...(hostLabel ? { hostLabel } : {}) }];
  });
}

const sidebarAutoScopeUnsupportedFetch = new WeakSet<object>();

/** What the owner daemon itself holds: its projects, their worktrees, and its order and unread marks. */
async function readOwner(fetchLike: SidebarFetch) {
  let catalog: UnknownRecord;
  if (sidebarAutoScopeUnsupportedFetch.has(fetchLike)) {
    catalog = await requireOk(fetchLike, "/api/v1/workspace/projects");
    if (catalog.desktopLocalSnapshotExists === true) {
      catalog = await requireOk(fetchLike, "/api/v1/workspace/projects?scope=desktopLocal");
    }
  } else {
    const auto = await request(fetchLike, "/api/v1/workspace/projects?scope=auto");
    if (ok(auto)) {
      const data = objectOf(auto.data);
      if (!data) throw new SidebarRequestError("HTTP_ERROR", `Sidebar inventory request failed (${auto.status})`);
      catalog = data;
    } else if (auto.status === 400 || auto.status === 404) {
      // Older daemons reject `scope=auto` with 400 INVALID_REQUEST (and legacy mocks return 404);
      // cache that per transport and fall back to the legacy two-step flow.
      sidebarAutoScopeUnsupportedFetch.add(fetchLike);
      catalog = await requireOk(fetchLike, "/api/v1/workspace/projects");
      if (catalog.desktopLocalSnapshotExists === true) {
        catalog = await requireOk(fetchLike, "/api/v1/workspace/projects?scope=desktopLocal");
      }
    } else {
      throw new SidebarRequestError("HTTP_ERROR", `Sidebar inventory request failed (${auto.status})`);
    }
  }
  const parsed = (Array.isArray(catalog.projects) ? catalog.projects : []).flatMap((raw) => projectOf(raw) ?? []);
  const listingFailures: Record<string, string> = {};
  for (const { project, ready } of parsed) if (!ready) listingFailures[project.workspaceId] = "Project unavailable";
  const ready = parsed.filter((entry) => entry.ready).map((entry) => entry.project);
  const rows: Record<string, Worktree[]> = {};
  const ownerOrders: Record<string, readonly string[]> = {};
  const unreadKeys: Record<string, boolean> = {};
  const stateRequest = request(fetchLike, "/api/v1/workspace/state").catch(() => null);
  // At most four listings are in flight, like discovery; one project's failure marks only it.
  let next = 0;
  const worker = async () => {
    while (next < ready.length) {
      const { workspaceId } = ready[next++];
      try {
        const data = await requireOk(fetchLike, `/api/v1/workspace/worktrees?workspaceId=${encodeURIComponent(workspaceId)}`);
        rows[workspaceId] = (Array.isArray(data.worktrees) ? data.worktrees : []).flatMap((raw) => worktreeOf(raw) ?? []);
        // Optional: a machine without `workspaceViewV1` keeps its own listing order, as does one
        // whose view read fails.
        const view = await request(fetchLike, `/api/v1/workspace/view?workspaceId=${encodeURIComponent(workspaceId)}`).catch(() => null);
        const decoded = view && ok(view) ? decodeWorkspaceView(objectOf(view.data)?.view) : null;
        if (decoded?.worktreeOrder?.length) ownerOrders[workspaceId] = decoded.worktreeOrder;
        const unreadLeaves = new Set(decoded?.marks.filter((mark) => mark.readAt === undefined).map((mark) => mark.leafId));
        if (unreadLeaves.size > 0) {
          const repoRoot = ready.find((project) => project.workspaceId === workspaceId)?.repoRoot;
          for (const row of rows[workspaceId]) {
            if (await showsLeaf(fetchLike, workspaceId, wireWorktreeKey(row, repoRoot), unreadLeaves)) {
              unreadKeys[worktreeActivityKey(workspaceId, row.path)] = true;
            }
          }
        }
      } catch (err) {
        if (!(err instanceof SidebarRequestError)) throw err;
        if (err.code === SIDEBAR_OFFLINE) throw err;
        listingFailures[workspaceId] = err.message;
      }
    }
  };
  await Promise.all(Array.from({ length: Math.min(4, ready.length) }, worker));
  return { parsed, rows, ownerOrders, unreadKeys, listingFailures, stateAnswer: await stateRequest };
}

async function inventoryModel(fetchLike: SidebarFetch): Promise<SidebarModel> {
  const { parsed, rows, ownerOrders, unreadKeys, listingFailures, stateAnswer } = await readOwner(fetchLike);
  const projects = parsed.map((entry) => entry.project);
  const ssh = stateAnswer && ok(stateAnswer) ? sshProjectsOf(stateAnswer.data, new Set(projects.map((p) => p.workspaceId))) : [];
  const model = buildSidebarModel({
    source: "inventory",
    generatedAt: new Date().toISOString(),
    projects: [...projects, ...ssh],
    activeProjectId: undefined,
    worktrees: [],
    inactiveProjectWorktrees: rows,
    hosts: [],
    remoteState: { hosts: {}, activeHostId: null, discovering: false },
    reachability: () => ({ supported: false, entry: null }),
    worktreeOrder: {},
    ownerOrders,
    collapsedGroupIds: new Set(),
    // No desktop published its preference, so nothing asks to hide the Supervisor entry: an
    // account-mode remote shows it, as the phone tab bar always does.
    advancedFeatures: true,
    listingFailures,
  });
  return Object.keys(unreadKeys).length === 0
    ? model
    : { ...model, signals: sidebarSessionSignals(model, { unreadWorktreeKeys: unreadKeys }) };
}

/** Whether a worktree's shared layout shows one of `leafIds`; an unreadable layout shows none. */
async function showsLeaf(
  fetchLike: SidebarFetch,
  workspaceId: string,
  worktreeKey: string | undefined,
  leafIds: ReadonlySet<string>,
): Promise<boolean> {
  if (!worktreeKey) return false;
  const answer = await request(
    fetchLike,
    `/api/v1/workspace/layout?workspaceId=${encodeURIComponent(workspaceId)}&worktreeKey=${encodeURIComponent(worktreeKey)}`,
  ).catch(() => null);
  if (!answer || !ok(answer)) return false;
  const has = (pane: unknown): boolean => {
    const node = objectOf(pane);
    if (!node) return false;
    return node.type === "leaf" ? leafIds.has(String(node.leafId)) : has(node.first) || has(node.second);
  };
  const tabs = objectOf(objectOf(answer.data)?.layout)?.tabs;
  return Array.isArray(tabs) && tabs.some((tab) => has(objectOf(tab)?.paneTree));
}

/**
 * The saved desktop model once no desktop is connected. It keeps every row only the desktop knows
 * (paired hosts, labels, groups) and takes the owner's current order and unread marks over it.
 */
async function savedModel(fetchLike: SidebarFetch, saved: SidebarModel): Promise<SidebarModel> {
  const model: SidebarModel = { ...saved, live: false };
  let owner: Awaited<ReturnType<typeof readOwner>>;
  try {
    owner = await readOwner(fetchLike);
  } catch (error) {
    // The saved rows stay on screen; the next change event reads the owner again.
    if (error instanceof SidebarRequestError) return model;
    throw error;
  }
  const { parsed, rows, ownerOrders, unreadKeys } = owner;
  const projects = parsed.map((entry) => entry.project);
  const ordered: SidebarModel = {
    ...model,
    projects: model.projects.map((project) => {
      const nodes = new Map(project.worktrees.map((node) => {
        const listed = rows[node.workspaceId]?.find((row) => row.path === node.path);
        const row: Worktree = {
          ...(listed ?? { path: node.path, head: "", branch: null, bare: false, detached: false, locked: null, prunable: null }),
          workspaceId: node.workspaceId,
        };
        return [row, node] as const;
      }));
      const worktrees = applyOwnerOrder([...nodes.keys()], project.groupId, projects, ownerOrders)
        .map((row) => nodes.get(row)!);
      return { ...project, worktrees };
    }),
  };
  return { ...ordered, signals: sidebarSessionSignals(ordered, { unreadWorktreeKeys: unreadKeys }) };
}

/** GET /api/v1/workspace/sidebar; `{model:null}`, a 404 or an unknown schema fall back to the inventory. */
export async function loadRemoteSidebar(fetchLike: SidebarFetch): Promise<RemoteSidebarResult> {
  try {
    const answer = await request(fetchLike, "/api/v1/workspace/sidebar");
    if (answer.status !== 404 && !ok(answer)) {
      return { kind: "error", code: "HTTP_ERROR", message: `Sidebar request failed (${answer.status})` };
    }
    const data = ok(answer) ? objectOf(answer.data) : null;
    const published = data?.model;
    const model = !isSidebarModel(published)
      ? await inventoryModel(fetchLike)
      : data?.live === false ? await savedModel(fetchLike, published) : published;
    return { kind: "ok", model: isLaneLifecycleModel(data?.lifecycle) ? applyLaneLifecycleModel(model, data.lifecycle) : model };
  } catch (err) {
    if (err instanceof SidebarRequestError) return { kind: "error", code: err.code, message: err.message };
    throw err;
  }
}
