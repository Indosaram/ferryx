// The desktop's role panes: what the supervisor's hub launched (its own pane, channel, worker and
// job panes) opens here once, as a background tab under its project, and never takes focus.
// Closing such a tab only hides it (`closeBackendSession`); it is opened again from the tab menu,
// attached to the same live session, so its history is there.
import { isTauri } from "@tauri-apps/api/core";
import { useCallback, useEffect, useMemo, useRef, useState, type MutableRefObject } from "react";

import { onAgentSpawned } from "../lib/agentSpawned";
import { parseRolePane, readHiddenRolePanes, rolePaneKey, rolePaneLabel, showRolePane } from "../lib/rolePanes";
import { confirmStopSupervisor, desktopSupervisorSession, type SupervisorSessionOutcome } from "../lib/supervisorSession";
import type { TerminalSessionSummary, Worktree } from "../lib/types";
import { attachedBackendSessionIds } from "./orphanAdoption";
import { owningWorktree, planRolePaneAdoption, rolePaneWorktree, type RolePaneCandidate } from "./rolePaneAdoption";
import { listWorkspaceSnapshots } from "./workspaceSnapshotCache";
import type { PreSpawnedBackend, WorkspaceState } from "./workspaceStore";

export type RolePaneMenu = {
  /** Live role panes of this window's projects that no tab shows, to open again. */
  readonly hidden: readonly { readonly key: string; readonly label: string }[];
  readonly reopen: (key: string) => Promise<void>;
  /** Asks first; `null` when the owner did not confirm. */
  readonly stopSupervisor: () => Promise<SupervisorSessionOutcome | null>;
  readonly startSupervisor: () => Promise<SupervisorSessionOutcome>;
  /** Names of the live role panes, shown or hidden, whose folder is in the worktree at `path`. */
  readonly runningIn: (path: string) => readonly string[];
};

type Adopt = (
  worktree: Worktree,
  backend: PreSpawnedBackend,
  label?: string,
  options?: { activate?: boolean; pinned?: boolean },
) => Promise<string | null>;

export function roleCandidates(live: readonly TerminalSessionSummary[]): RolePaneCandidate[] {
  return live.flatMap((summary) => {
    const rolePane = parseRolePane(summary.rolePane);
    if (!rolePane || summary.running === false) return [];
    return [{
      backendSessionId: summary.sessionId,
      rolePane,
      path: summary.worktreePath,
      daemonEpoch: summary.targetEpoch ?? summary.daemonEpoch ?? null,
      incarnation: summary.incarnation ?? null,
    }];
  });
}

/** Role panes the other projects of this window show in a tab. */
function attachedElsewhere(workspaceId: string): Set<string> {
  const ids = new Set<string>();
  for (const [id, snapshot] of listWorkspaceSnapshots()) {
    if (id === workspaceId) continue;
    for (const backend of attachedBackendSessionIds(snapshot)) ids.add(backend);
  }
  return ids;
}

export function useRolePanes(input: {
  readonly workspaceId: string;
  readonly state: WorkspaceState;
  readonly stateRef: MutableRefObject<WorkspaceState>;
  readonly mountedWorkspaceIdRef: MutableRefObject<string>;
  readonly adopt: Adopt;
  readonly dropTab: (tabId: string) => void;
  readonly list: (() => Promise<TerminalSessionSummary[]>) | undefined;
}): RolePaneMenu {
  const { workspaceId, state, stateRef, mountedWorkspaceIdRef } = input;
  const latest = useRef(input);
  latest.current = input;
  const [inventory, setInventory] = useState<readonly RolePaneCandidate[]>([]);
  // Backend ids being opened, so two listings that cross cannot open one pane twice.
  const opening = useRef(new Set<string>());

  const refresh = useCallback(async (): Promise<RolePaneCandidate[] | null> => {
    const list = latest.current.list;
    if (!list) return null;
    let live: TerminalSessionSummary[];
    try {
      live = await list();
    } catch {
      // The inventory is unknown: nothing is opened or listed from a guess.
      return null;
    }
    if (mountedWorkspaceIdRef.current !== workspaceId) return null;
    const candidates = roleCandidates(live).filter((candidate) => rolePaneWorktree(stateRef.current.worktrees, candidate) !== null);
    setInventory(candidates);
    return candidates;
  }, [mountedWorkspaceIdRef, stateRef, workspaceId]);

  const open = useCallback(async (candidates: readonly RolePaneCandidate[], hidden: ReadonlySet<string>, activate: boolean) => {
    const liveBackendIds = new Set(candidates.map((candidate) => candidate.backendSessionId));
    const shownElsewhere = attachedElsewhere(workspaceId);
    const done = new Set<string>();
    for (const candidate of candidates) {
      const key = rolePaneKey(candidate.rolePane);
      if (done.has(key) || opening.current.has(candidate.backendSessionId)) continue;
      const plan = planRolePaneAdoption(stateRef.current, candidate, { hidden, liveBackendIds, shownElsewhere });
      if (!plan) continue;
      done.add(key);
      opening.current.add(candidate.backendSessionId);
      try {
        for (const tabId of plan.replaceTabIds) latest.current.dropTab(tabId);
        await latest.current.adopt(plan.worktree, plan.backend, plan.label, { activate, pinned: plan.pinned });
      } finally {
        opening.current.delete(candidate.backendSessionId);
      }
    }
  }, [stateRef, workspaceId]);

  const sync = useCallback(async () => {
    const candidates = await refresh();
    if (candidates) await open(candidates, readHiddenRolePanes(), false);
  }, [open, refresh]);

  const worktreesKey = state.worktrees.map((worktree) => worktree.path).join("\n");
  useEffect(() => {
    if (!worktreesKey) return;
    void sync();
  }, [sync, worktreesKey]);

  useEffect(() => {
    if (!isTauri()) return;
    let disposed = false;
    let unlisten: (() => void) | undefined;
    void onAgentSpawned((event) => {
      if (!event.role || event.parentSessionId) return;
      // The supervisor's and a channel's pane run in the hub's folder, which belongs to no project.
      if (event.workspaceId !== workspaceId && event.role.role !== "supervisor" && event.role.role !== "channel") return;
      void sync();
    })
      .then((stop) => {
        if (disposed) stop();
        else unlisten = stop;
      })
      .catch(() => undefined);
    return () => {
      disposed = true;
      unlisten?.();
    };
  }, [sync, workspaceId]);

  const hidden = useMemo(() => {
    const shown = new Set([...attachedBackendSessionIds(state), ...attachedElsewhere(workspaceId)]);
    const rows = new Map<string, string>();
    for (const candidate of inventory) {
      if (shown.has(candidate.backendSessionId)) continue;
      const key = rolePaneKey(candidate.rolePane);
      if (!rows.has(key)) rows.set(key, rolePaneLabel(candidate.rolePane));
    }
    return [...rows].map(([key, label]) => ({ key, label }));
  }, [inventory, state, workspaceId]);

  const reopen = useCallback(async (key: string) => {
    const candidates = (await refresh()) ?? [];
    const chosen = candidates.filter((candidate) => rolePaneKey(candidate.rolePane) === key);
    const first = chosen[0];
    if (!first) return;
    showRolePane(first.rolePane);
    await open(chosen, new Set(), true);
  }, [open, refresh]);

  const stopSupervisor = useCallback(async () => {
    if (!(await confirmStopSupervisor())) return null;
    const outcome = await desktopSupervisorSession("stop");
    await refresh();
    return outcome;
  }, [refresh]);

  const startSupervisor = useCallback(async () => {
    const outcome = await desktopSupervisorSession("start");
    if (outcome.ok) {
      showRolePane({ role: "supervisor" });
      await sync();
    }
    return outcome;
  }, [sync]);

  const runningIn = useCallback((path: string) => {
    const names = new Set<string>();
    for (const candidate of inventory) {
      if (owningWorktree(stateRef.current.worktrees, candidate.path)?.path === path) names.add(rolePaneLabel(candidate.rolePane));
    }
    return [...names];
  }, [inventory, stateRef]);

  return useMemo(() => ({ hidden, reopen, stopSupervisor, startSupervisor, runningIn }), [hidden, reopen, stopSupervisor, startSupervisor, runningIn]);
}
