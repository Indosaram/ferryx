import type { RegisteredProject } from "./tauri";
import type { TerminalLifecycle, TerminalSession } from "./types";
import type { SidebarHost } from "../components/sidebar/sidebarLabels";
import type { RemoteHostState } from "../state/remoteHostStore";
import type { WorktreeOrder } from "./sidebarPersistence";
import { resolveSshHostToPairedHost } from "./machineGroups";

const LIVE_TERMINAL_LIFECYCLES: ReadonlySet<TerminalLifecycle> = new Set([
  "starting",
  "working",
  "waiting",
  "running",
]);

const pairedRootKey = (hostId: string, repoRoot: string) =>
  `${hostId}\0${repoRoot.replace(/\\/g, "/").replace(/\/+$/, "").toLowerCase()}`;

/**
 * The one rule every consumer shares: the `daemon:*` project in `projects` that an `ssh:*`
 * project duplicates, meaning its SSH host resolves to that paired machine and both name the same
 * root. Undefined for every other project.
 */
export function pairedDuplicateMatcher(
  projects: readonly RegisteredProject[],
  hosts: readonly SidebarHost[],
  remoteState: RemoteHostState,
): (project: RegisteredProject) => string | undefined {
  const sshToPaired = resolveSshHostToPairedHost(hosts, remoteState);
  const pairedByRoot = new Map<string, string>();
  if (sshToPaired.size > 0) {
    for (const project of projects) {
      if (project.target?.kind !== "pairedDaemon") continue;
      const key = pairedRootKey(project.target.hostId, project.repoRoot);
      if (!pairedByRoot.has(key)) pairedByRoot.set(key, project.workspaceId);
    }
  }
  return (project) => {
    if (project.target?.kind !== "ssh" || pairedByRoot.size === 0) return undefined;
    const pairedHostId = sshToPaired.get(project.target.hostId);
    return pairedHostId ? pairedByRoot.get(pairedRootKey(pairedHostId, project.repoRoot)) : undefined;
  };
}

/**
 * Returns `true` iff any terminal session in the workspace is actively live.
 * Both `"exited"` and `"failed"` are terminal non-live states and do not block promotion.
 */
export function hasLiveWorkspaceSessions(
  sessions: Record<string, TerminalSession> | undefined,
): boolean {
  if (!sessions) return false;
  for (const session of Object.values(sessions)) {
    if (LIVE_TERMINAL_LIFECYCLES.has(session.lifecycle)) {
      return true;
    }
  }
  return false;
}

export type PromotionPlan = {
  readonly remaps: ReadonlyMap<string, string>;
  readonly holdoverSshIds: ReadonlySet<string>;
};

/**
 * Finds local `ssh:*` projects whose physical machine + normalized repoRoot match a paired
 * `daemon:*` project in `targetProjects` (the effective projects list, including account-only
 * `daemon:*` entries).
 *
 * Matched `ssh:*` projects with live PTYs are placed in `holdoverSshIds` instead of `remaps`.
 */
export function findPromotableSshProjects(
  localProjects: readonly RegisteredProject[],
  targetProjects: readonly RegisteredProject[],
  hosts: readonly SidebarHost[],
  remoteState: RemoteHostState,
  liveSshWorkspaceIds: ReadonlySet<string>,
): PromotionPlan {
  const remaps = new Map<string, string>();
  const holdoverSshIds = new Set<string>();
  const duplicateOf = pairedDuplicateMatcher(targetProjects, hosts, remoteState);
  for (const project of localProjects) {
    const daemonWorkspaceId = duplicateOf(project);
    if (!daemonWorkspaceId) continue;
    if (liveSshWorkspaceIds.has(project.workspaceId)) {
      holdoverSshIds.add(project.workspaceId);
    } else {
      remaps.set(project.workspaceId, daemonWorkspaceId);
    }
  }

  return { remaps, holdoverSshIds };
}

export type ProjectPromotionState = {
  readonly localProjects: readonly RegisteredProject[];
  readonly activeProjectId: string;
  readonly worktreeOrder: WorktreeOrder;
  readonly collapsedGroupIds: ReadonlySet<string>;
};

export type ProjectPromotionResult = {
  readonly changed: boolean;
  readonly localProjects: RegisteredProject[];
  readonly activeProjectId: string;
  readonly worktreeOrder: WorktreeOrder;
  readonly collapsedGroupIds: ReadonlySet<string>;
};

function remapEntryId(entry: string, remaps: ReadonlyMap<string, string>): string {
  const direct = remaps.get(entry);
  if (direct) return direct;
  for (const [sshId, daemonId] of remaps) {
    const prefix = `${sshId}:`;
    if (entry.startsWith(prefix)) {
      return `${daemonId}:${entry.slice(prefix.length)}`;
    }
  }
  return entry;
}

function appendUnique(target: string[], entries: readonly string[], remaps: ReadonlyMap<string, string>): void {
  const seen = new Set(target);
  for (const raw of entries) {
    const next = remapEntryId(raw, remaps);
    if (!seen.has(next)) {
      seen.add(next);
      target.push(next);
    }
  }
}

function worktreeOrdersEqual(a: WorktreeOrder, b: WorktreeOrder): boolean {
  const aKeys = Object.keys(a);
  const bKeys = Object.keys(b);
  if (aKeys.length !== bKeys.length) return false;
  for (const key of aKeys) {
    const aList = a[key];
    const bList = b[key];
    if (!bList || aList.length !== bList.length) return false;
    for (let i = 0; i < aList.length; i += 1) {
      if (aList[i] !== bList[i]) return false;
    }
  }
  return true;
}

function setsEqual(a: ReadonlySet<string>, b: ReadonlySet<string>): boolean {
  if (a.size !== b.size) return false;
  for (const value of a) {
    if (!b.has(value)) return false;
  }
  return true;
}

/**
 * Applies `ssh:* -> daemon:*` remaps to local persisted state without clobbering or duplicating
 * existing `daemon:*` entries. Idempotent when run repeatedly.
 */
export function applyProjectPromotion(
  state: ProjectPromotionState,
  remaps: ReadonlyMap<string, string>,
): ProjectPromotionResult {
  if (remaps.size === 0) {
    return {
      changed: false,
      localProjects: [...state.localProjects],
      activeProjectId: state.activeProjectId,
      worktreeOrder: state.worktreeOrder,
      collapsedGroupIds: state.collapsedGroupIds,
    };
  }

  // 1. Drop promoted ssh:* projects from localProjects without touching daemon:* entries.
  const nextLocalProjects = state.localProjects.filter(
    (project) => !remaps.has(project.workspaceId),
  );
  const localProjectsChanged = nextLocalProjects.length !== state.localProjects.length;

  // 2. Remap activeProjectId if currently pointing to a promoted ssh:* project.
  const nextActiveProjectId = remaps.get(state.activeProjectId) ?? state.activeProjectId;
  const activeChanged = nextActiveProjectId !== state.activeProjectId;

  // 3. Migrate local worktreeOrder non-destructively:
  //    - Preserve existing non-empty worktreeOrder[daemonId] first
  //    - Rewrite inner `${sshId}:` prefixes -> `${daemonId}:`
  //    - Append non-duplicate remapped entries from worktreeOrder[sshId], then drop sshId key
  const nextWorktreeOrder: WorktreeOrder = {};
  for (const [groupKey, entries] of Object.entries(state.worktreeOrder)) {
    if (remaps.has(groupKey)) continue;
    const remapped: string[] = [];
    appendUnique(remapped, entries, remaps);
    nextWorktreeOrder[groupKey] = remapped;
  }
  for (const [sshId, daemonId] of remaps) {
    const sshEntries = state.worktreeOrder[sshId];
    if (!sshEntries) continue;
    const existing = nextWorktreeOrder[daemonId] ? [...nextWorktreeOrder[daemonId]] : [];
    appendUnique(existing, sshEntries, remaps);
    nextWorktreeOrder[daemonId] = existing;
  }
  const worktreeOrderChanged = !worktreeOrdersEqual(state.worktreeOrder, nextWorktreeOrder);

  // 4. Remap collapsedGroupIds without duplicating daemonId if already collapsed.
  const nextCollapsed = new Set<string>();
  for (const groupId of state.collapsedGroupIds) {
    nextCollapsed.add(remaps.get(groupId) ?? groupId);
  }
  const collapsedChanged = !setsEqual(state.collapsedGroupIds, nextCollapsed);

  const changed = localProjectsChanged || activeChanged || worktreeOrderChanged || collapsedChanged;
  return {
    changed,
    localProjects: nextLocalProjects,
    activeProjectId: nextActiveProjectId,
    worktreeOrder: worktreeOrderChanged ? nextWorktreeOrder : state.worktreeOrder,
    collapsedGroupIds: collapsedChanged ? nextCollapsed : state.collapsedGroupIds,
  };
}
