import { useEffect, useRef } from "react";

import type { SidebarHost } from "../components/sidebar/sidebarLabels";
import { persistActiveProjectId, persistProjects } from "../lib/appShellPersistence";
import { applyProjectPromotion, findPromotableSshProjects, hasLiveWorkspaceSessions } from "../lib/projectPromotion";
import {
  loadCollapsedProjects,
  loadWorktreeOrder,
  persistCollapsedProjects,
  persistWorktreeOrder,
} from "../lib/sidebarPersistence";
import type { RegisteredProject } from "../lib/tauri";
import { clearHmrWorkspaceState } from "./hmrWorkspaceState";
import type { RemoteHostState } from "./remoteHostStore";
import { clearWorkspaceSnapshot, getWorkspaceSnapshot, isSavedSessionUnread, listWorkspaceSnapshots } from "./workspaceSnapshotCache";
import type { WorkspaceState } from "./workspaceStore";

/**
 * The local `ssh:*` workspaces that hold a live PTY, sorted and NUL-joined so a caller can keep
 * one `Set` per membership. The rendered workspace reads `activeState`; every other workspace
 * reads its parked snapshot. While the saved session could not be read, a workspace without panes
 * counts as holding one: nobody has looked yet.
 */
export function liveSshWorkspaceKey(
  localProjects: readonly RegisteredProject[],
  activeWorkspaceId: string | undefined,
  activeState: WorkspaceState | null,
  parkedSnapshots: ReadonlyArray<readonly [string, WorkspaceState]>,
): string {
  const parkedById = new Map<string, WorkspaceState>(parkedSnapshots);
  const liveIds: string[] = [];
  for (const project of localProjects) {
    if (project.target?.kind !== "ssh") continue;
    const workspaceState = project.workspaceId === activeWorkspaceId && activeState
      ? activeState
      : parkedById.get(project.workspaceId) ?? getWorkspaceSnapshot(project.workspaceId);
    const isUnread = isSavedSessionUnread() && Object.keys(workspaceState?.sessions ?? {}).length === 0;
    if (isUnread || hasLiveWorkspaceSessions(workspaceState?.sessions)) liveIds.push(project.workspaceId);
  }
  return liveIds.sort().join("\0");
}

/**
 * Folds every local `ssh:*` project that duplicates a paired `daemon:*` project of the same
 * machine and root into that project, once none of its PTYs is live. It never touches a session:
 * a project with a live PTY stays until its last session ends.
 */
export function useSshProjectPromotion({
  localProjects,
  projects,
  sshHosts,
  remoteState,
  liveSshWorkspaceIds,
  activeProjectId,
  currentState,
  setLocalProjects,
  setActiveProjectId,
}: {
  localProjects: readonly RegisteredProject[];
  /** The effective list, so a `daemon:*` project known only from the account document counts. */
  projects: readonly RegisteredProject[];
  sshHosts: readonly SidebarHost[];
  remoteState: RemoteHostState;
  liveSshWorkspaceIds: ReadonlySet<string>;
  activeProjectId: string;
  /** The rendered workspace's live state, read when a promotion is about to run. */
  currentState: () => WorkspaceState | null;
  setLocalProjects: (projects: RegisteredProject[]) => void;
  setActiveProjectId: (workspaceId: string) => void;
}): void {
  const currentStateRef = useRef(currentState);
  currentStateRef.current = currentState;
  useEffect(() => {
    // The observed set reaches this effect a commit late, so a session that started in the same
    // commit is read again here before anything is promoted away.
    const active = currentStateRef.current();
    const liveNow = liveSshWorkspaceKey(localProjects, active?.workspaceId, active, listWorkspaceSnapshots());
    const live = liveNow ? new Set([...liveSshWorkspaceIds, ...liveNow.split("\0")]) : liveSshWorkspaceIds;
    const { remaps } = findPromotableSshProjects(localProjects, projects, sshHosts, remoteState, live);
    if (remaps.size === 0) return;
    const collapsedGroupIds = loadCollapsedProjects() ?? new Set<string>();
    const worktreeOrder = loadWorktreeOrder();
    const promoted = applyProjectPromotion({ localProjects, activeProjectId, worktreeOrder, collapsedGroupIds }, remaps);
    if (!promoted.changed) return;
    if (promoted.localProjects.length !== localProjects.length) {
      setLocalProjects(promoted.localProjects);
      persistProjects(promoted.localProjects);
    }
    if (promoted.activeProjectId !== activeProjectId) {
      setActiveProjectId(promoted.activeProjectId);
      persistActiveProjectId(promoted.activeProjectId);
    }
    // Local order only matters before its one-time import; afterwards this write is a no-op and
    // the server-owned lane order already keys the paired project by its machine.
    if (promoted.worktreeOrder !== worktreeOrder) persistWorktreeOrder(promoted.worktreeOrder);
    if (promoted.collapsedGroupIds !== collapsedGroupIds) persistCollapsedProjects(new Set(promoted.collapsedGroupIds));
    // Every PTY of a promoted project has ended, so only its parked layout remains.
    for (const sshId of remaps.keys()) {
      clearWorkspaceSnapshot(sshId);
      clearHmrWorkspaceState(sshId);
    }
  }, [localProjects, projects, sshHosts, remoteState, liveSshWorkspaceIds, activeProjectId, setLocalProjects, setActiveProjectId]);
}
