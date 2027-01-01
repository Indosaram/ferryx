import { useEffect, useRef, useSyncExternalStore } from "react";

import { deserializeWorkspaceState, serializeWorkspaceState } from "../lib/sessionPersistence";
import { resetAgentAutoResumeGuard } from "../lib/agentAutoResume";
import { loadGeneralSettings } from "../lib/generalSettings";
import { isPairedWorkspaceId, isRemoteWorkspaceId } from "../lib/remoteProject";
import {
  createStandbyBackendSessionId,
  registerSessionSnapshot,
  setSessionSleeping,
} from "../lib/sessionLifecycle";
import { describeTerminal, getHostBootTimeMs, isTauriRuntime, listTerminalSessions, loadSession } from "../lib/tauri";
import { resolveReplacedSessions } from "../lib/localPaneRebind";
import { withTimeout } from "../lib/withTimeout";
import { defaultTauriTransport } from "../lib/terminalTransport/tauriTransport";
import { isTerminalTab, type LayoutState, type PersistedWorkspaceSession } from "../lib/types";
import { switchDebug } from "../lib/switchDebug";
import { getHmrWorkspaceState } from "./hmrWorkspaceState";
import { recallLayoutRecords } from "./layoutMemories";
import { recallPublished, worktreeLayoutKey } from "./layoutSync";
import { getWorkspaceSnapshot, setSavedSessionUnread, setWorkspaceSnapshot } from "./workspaceSnapshotCache";
import type { WorkspaceState } from "./workspaceStore";

function hasAnyTabs(state: WorkspaceState): boolean {
  return state.layout.tabs.length > 0 || Object.values(state.worktreeLayouts ?? {}).some((layout) => layout.tabs.length > 0);
}

/**
 * What the window got for the project while the file was read is newer than the file. Worktrees that
 * got nothing take their saved tabs.
 */
function withSavedLayouts(live: WorkspaceState, saved: WorkspaceState): WorkspaceState {
  const layoutsOf = (state: WorkspaceState) => ({
    ...state.worktreeLayouts,
    ...(state.activeWorktreePath ? { [worktreeLayoutKey(state.worktreeLayouts, state.activeWorktreePath)]: state.layout } : {}),
  });
  const worktreeLayouts: Record<string, LayoutState> = layoutsOf(live);
  for (const [path, layout] of Object.entries(layoutsOf(saved))) {
    const key = worktreeLayoutKey(worktreeLayouts, path);
    if (!worktreeLayouts[key]?.tabs.length) worktreeLayouts[key] = layout;
  }
  const shown = live.activeWorktreePath ? worktreeLayouts[worktreeLayoutKey(worktreeLayouts, live.activeWorktreePath)] : undefined;
  return { ...live, worktreeLayouts, layout: shown ?? live.layout, sessions: { ...saved.sessions, ...live.sessions } };
}

export type WorkspaceRestoreStatus = "idle" | "loading" | "restored" | "failed";

const restoreStatusByWorkspace = new Map<string, WorkspaceRestoreStatus>();
const preloadedRestoreStateByWorkspace = new Map<string, WorkspaceState | null>();
const restoreStatusListeners = new Set<() => void>();
// Workspaces restored while the daemon inventory was unavailable: their local sessions sit in
// `remoteConnectionState: "reconnecting"` until a later inventory answer settles them.
const pendingLocalReconcileWorkspaces = new Set<string>();

export type LocalLiveSessionMap = Map<string, { daemonEpoch: string | null; running: boolean; incarnation?: string | null; recoveryAuthority?: import("../lib/tauri").RecoveryAuthorityEvidence | null }>;

function hasReconnectingLocalSession(state: WorkspaceState): boolean {
  return Object.values(state.sessions).some(
    (session) =>
      session.remoteConnectionState === "reconnecting" &&
      !isRemoteWorkspaceId(session.workspaceId) &&
      !isPairedWorkspaceId(session.workspaceId),
  );
}


function subscribeRestoreStatus(listener: () => void) {
  restoreStatusListeners.add(listener);
  return () => { restoreStatusListeners.delete(listener); };
}

export function getWorkspaceRestoreStatus(workspaceId: string): WorkspaceRestoreStatus {
  return restoreStatusByWorkspace.get(workspaceId) ?? "idle";
}

/**
 * Whether this window holds none of a workspace's tabs because its saved ones were not read yet: the
 * start could not read them, or the project was opened while its registration fails or its machine is
 * offline. The restore keeps a layout that has tabs, so tabs added now would replace the saved ones.
 */
export function isWorkspaceUnread(workspaceId: string): boolean {
  if (getWorkspaceRestoreStatus(workspaceId) === "restored" || preloadedRestoreStateByWorkspace.has(workspaceId)) return false;
  const here = getWorkspaceSnapshot(workspaceId);
  return !here || !hasAnyTabs(here);
}

export function setWorkspaceRestoreStatus(workspaceId: string, status: WorkspaceRestoreStatus): void {
  if (getWorkspaceRestoreStatus(workspaceId) === status) return;
  restoreStatusByWorkspace.set(workspaceId, status);
  for (const listener of restoreStatusListeners) listener();
}

/**
 * Switching back to a project must recover its tabs. When the in-memory snapshot
 * for that workspace is gone (fresh mount, cleared cache), a previously
 * "restored" workspace has to read from disk again instead of short-circuiting.
 */
export function reopenWorkspaceRestore(workspaceId: string): void {
  if (restoreStatusByWorkspace.get(workspaceId) === "restored") {
    setWorkspaceRestoreStatus(workspaceId, "idle");
  }
}

export function resetWorkspaceRestore(workspaceId?: string): void {
  if (workspaceId) {
    restoreStatusByWorkspace.delete(workspaceId);
    preloadedRestoreStateByWorkspace.delete(workspaceId);
    pendingLocalReconcileWorkspaces.delete(workspaceId);
  } else {
    restoreStatusByWorkspace.clear();
    preloadedRestoreStateByWorkspace.clear();
    pendingLocalReconcileWorkspaces.clear();
  }
  resetAgentAutoResumeGuard(workspaceId);
}

export type UseWorkspaceRestoreOptions = {
  workspaceId: string;
  recoveredFromHmr: boolean;
  restoreWorkspace: (state: WorkspaceState) => void;
  reconcileLocalSessions?: () => void;
  loadSessionFn?: () => Promise<unknown>;
  listLiveBackendSessionIdsFn?: () => Promise<
    | Iterable<string | { sessionId: string; daemonEpoch?: string | null; incarnation?: string | null; worktreePath?: string | null; running?: boolean }>
    | {
        complete?: boolean;
        epoch?: string | null;
        daemonEpoch?: string | null;
        sessionIds?: Iterable<string>;
        sessions?: Iterable<string | { sessionId: string; daemonEpoch?: string | null; incarnation?: string | null; worktreePath?: string | null; running?: boolean }>;
      }
    | null
  >;
  /** Host boot wall-clock (ms); pre-boot local daemon epochs prove process exit. */
  hostBootTimeMsFn?: () => Promise<number | null>;
  enabled?: boolean;
};

export async function defaultListLiveBackendSessionIds(): Promise<Array<{ sessionId: string; daemonEpoch?: string | null; incarnation?: string | null; worktreePath?: string | null; running?: boolean; continuity?: import("../lib/types").PaneContinuity | null }>> {
  if (isTauriRuntime()) {
    const liveSummaries = await listTerminalSessions();
    return liveSummaries.map((candidate) => ({
      sessionId: candidate.sessionId,
      daemonEpoch: candidate.daemonEpoch ?? null,
      incarnation: candidate.incarnation ?? null,
      worktreePath: candidate.worktreePath ?? null,
      running: candidate.running ?? true,
      ...(candidate.continuity ? { continuity: candidate.continuity } : {}),
    }));
  }
  const liveSessions = await defaultTauriTransport.listSessions();
  return liveSessions.map((candidate) => ({
    sessionId: candidate.sessionId,
    daemonEpoch: candidate.daemonEpoch ?? null,
    incarnation: candidate.incarnation ?? null,
    worktreePath: candidate.worktreePath ?? null,
    running: candidate.running ?? true,
  }));
}

function activeRestoreSessionIds(state: WorkspaceState): Set<string> {
  const sessionIds = new Set<string>();
  const focusedGroupId = state.layout.focusedGroupId;
  const activeTabId = focusedGroupId
    ? state.layout.tabGroups?.[focusedGroupId]?.activeTabId ?? state.layout.activeTabId
    : state.layout.activeTabId;
  if (!activeTabId) return sessionIds;
  const tab = state.layout.tabs.find((candidate) => candidate.id === activeTabId);
  if (!tab || !isTerminalTab(tab)) return sessionIds;
  sessionIds.add(tab.sessionId);
  const tabLayout = state.layout.layoutsByTabId?.[activeTabId];
  for (const sessionId of Object.values(tabLayout?.sessionIdsByLeafId ?? {})) {
    if (sessionId) sessionIds.add(sessionId);
  }
  return sessionIds;
}

export function prepareDiskRestoredState(
  workspaceId: string,
  state: WorkspaceState,
  policy = loadGeneralSettings().sessionRestorePolicy,
): WorkspaceState {
  const activeSessionIds = activeRestoreSessionIds(state);
  const sessions = Object.fromEntries(
    Object.entries(state.sessions).map(([id, session]) => {
      const isLocal = !isRemoteWorkspaceId(session.workspaceId) && !isPairedWorkspaceId(session.workspaceId);
      const isPaired = isPairedWorkspaceId(session.workspaceId);
      const isMissing = session.backendSessionId === null;
      const shouldSleep = (isLocal || isPaired) && isMissing && (
        policy === "lazy" || (policy === "activeOnly" && !activeSessionIds.has(id))
      );
      // Every sleeping local session gets a frontend-only standby identity. This prevents
      // App's legacy eager-recovery pass from spawning either shells or fallback shells for
      // agents. Agent reconnect logic treats this identity as process-absent and can resume
      // the provider session transparently when the pane is focused.
      const nextSession = {
        ...session,
        lastOutputSequence: null,
        ...(shouldSleep
          ? {
              backendSessionId: createStandbyBackendSessionId(id),
              processState: session.processState === "hibernated" ? "hibernated" as const : "standby" as const,
              lifecycle: "exited" as const,
              reconnectLifecycle: "idle" as const,
            }
          : {}),
      };
      setSessionSleeping(id, shouldSleep);
      registerSessionSnapshot(nextSession, state.activityBySessionId?.[id]?.state);
      return [id, nextSession];
    }),
  );
  return {
    ...state,
    workspaceId,
    sessions,
  };
}

/** How long a closed window's panes wait for one owner's answer. */
export const OWNER_ANSWER_TIMEOUT_MS = 10_000;

/**
 * One workspace of a saved session, read against what the daemon runs now. The file can be another
 * window's: its unsent layout edits belong to that window's layout and are not taken in here.
 */
export async function readSavedWorkspace(workspaceId: string, saved: PersistedWorkspaceSession): Promise<WorkspaceState | null> {
  recallPublished(saved);
  const [live, hostBootMs] = await Promise.all([
    withTimeout(defaultListLiveBackendSessionIds(), OWNER_ANSWER_TIMEOUT_MS, "daemon session list").catch((error: unknown) => {
      console.warn("Read a saved workspace without the daemon's sessions:", error);
      return null;
    }),
    Promise.resolve().then(() => getHostBootTimeMs()).catch(() => null),
  ]);
  return deserializeWorkspaceState(workspaceId, saved, await resolveReplacedSessions(workspaceId, saved, live, describeTerminal), { hostBootMs });
}

export async function preloadWorkspaceSnapshots(
  workspaceIds: readonly string[],
  session: PersistedWorkspaceSession | null | (() => Promise<unknown>) = loadSession,
  listLiveBackendSessionIdsFn: UseWorkspaceRestoreOptions["listLiveBackendSessionIdsFn"] =
    defaultListLiveBackendSessionIds,
  hostBootTimeMsFn: () => Promise<number | null> = getHostBootTimeMs,
): Promise<void> {
  switchDebug("workspace.preload.start", { workspaceIds });
  const persistedSession = (typeof session === "function" ? await session() : session) as PersistedWorkspaceSession | null;
  // Asked again after a failed read, and answered this time.
  if (typeof session === "function") setSavedSessionUnread(false);
  if (!persistedSession) {
    switchDebug("workspace.preload.empty", { workspaceIds });
    for (const workspaceId of workspaceIds) {
      preloadedRestoreStateByWorkspace.set(workspaceId, null);
    }
    return;
  }
  recallLayoutRecords(persistedSession);
  const [liveBackendIds, hostBootMs] = await Promise.all([
    Promise.resolve().then(() => listLiveBackendSessionIdsFn()).catch((error: unknown) => {
      // Inventory failure is uncertainty, not loss of the persisted identity. Loading
      // the persisted session itself still rejects before this boundary.
      console.warn("Restore deferred daemon reconciliation:", error);
      return null;
    }),
    Promise.resolve().then(() => hostBootTimeMsFn()).catch(() => null),
  ]);
  switchDebug("workspace.preload.loaded", {
    workspaceIds,
    persistedWorkspaceIds: Object.keys(persistedSession.workspaces ?? {}),
    liveBackendShape: Array.isArray(liveBackendIds)
      ? `array:${liveBackendIds.length}`
      : liveBackendIds === null
        ? "null"
        : typeof liveBackendIds,
  });

  // Asked for every workspace at once: a silent daemon costs startup one deadline, not one each.
  const inventories = await Promise.all(workspaceIds.map((workspaceId) =>
    resolveReplacedSessions(workspaceId, persistedSession, liveBackendIds, describeTerminal)));
  for (const [index, workspaceId] of workspaceIds.entries()) {
    const restoredState = deserializeWorkspaceState(
      workspaceId,
      persistedSession,
      inventories[index],
      { hostBootMs },
    );
    if (!restoredState) {
      switchDebug("workspace.preload.missing", { workspaceId });
      preloadedRestoreStateByWorkspace.set(workspaceId, null);
      continue;
    }
    const savedState = prepareDiskRestoredState(workspaceId, restoredState);
    const live = getWorkspaceSnapshot(workspaceId);
    const preparedState = live && hasAnyTabs(live) ? withSavedLayouts(live, savedState) : savedState;
    if (hasReconnectingLocalSession(preparedState)) pendingLocalReconcileWorkspaces.add(workspaceId);
    setWorkspaceSnapshot(workspaceId, preparedState);
    preloadedRestoreStateByWorkspace.set(workspaceId, preparedState);
    switchDebug("workspace.preload.snapshot", {
      workspaceId,
      activeWorktreePath: preparedState.activeWorktreePath,
      worktreeCount: preparedState.worktrees.length,
      tabCount: preparedState.layout.tabs.length,
      tabIds: preparedState.layout.tabs.map((tab) => tab.id),
      sessionCount: Object.keys(preparedState.sessions).length,
      missingBackendSessionIds: Object.values(preparedState.sessions)
        .filter((session) => session.backendSessionId === null)
        .map((session) => session.id),
    });
  }
  switchDebug("workspace.preload.complete", { workspaceIds });
}

export function useWorkspaceRestore({
  workspaceId,
  recoveredFromHmr,
  restoreWorkspace,
  reconcileLocalSessions,
  loadSessionFn = loadSession,
  listLiveBackendSessionIdsFn = defaultListLiveBackendSessionIds,
  hostBootTimeMsFn = getHostBootTimeMs,
  enabled = true,
}: UseWorkspaceRestoreOptions): WorkspaceRestoreStatus {
  const reconcileLocalSessionsRef = useRef(reconcileLocalSessions);
  reconcileLocalSessionsRef.current = reconcileLocalSessions;
  const listLiveBackendSessionIdsRef = useRef(listLiveBackendSessionIdsFn);
  listLiveBackendSessionIdsRef.current = listLiveBackendSessionIdsFn;

  useEffect(() => {
    if (!enabled) {
      switchDebug("workspace.restore.gated", { workspaceId });
      return;
    }

    if (preloadedRestoreStateByWorkspace.has(workspaceId)) {
      const preloadedState = preloadedRestoreStateByWorkspace.get(workspaceId) ?? null;
      preloadedRestoreStateByWorkspace.delete(workspaceId);
      // The preload is the disk state captured at boot, but it is only applied once this
      // workspace's registration completes, which can happen hours later (for example after a
      // focus-triggered registration retry). The mounted store was seeded from the same preload and
      // has kept the snapshot current since, so restore from that live snapshot: replaying the
      // boot-time copy would roll the layout back and drop every pane created in the meantime.
      const stateToRestore = preloadedState ? getWorkspaceSnapshot(workspaceId) ?? preloadedState : null;

      if (recoveredFromHmr) {
        switchDebug("workspace.restore.preloaded.skipped-hmr", {
          workspaceId,
          action: "skipped-hmr",
          hasState: Boolean(preloadedState),
          tabCount: preloadedState?.layout.tabs.length ?? 0,
          sessionCount: preloadedState ? Object.keys(preloadedState.sessions).length : 0,
        });
        setWorkspaceRestoreStatus(workspaceId, "restored");
        return;
      }

      switchDebug("workspace.restore.preloaded", {
        workspaceId,
        action: "applied",
        hasState: Boolean(stateToRestore),
        source: stateToRestore === preloadedState ? "preload" : "live-snapshot",
        tabCount: stateToRestore?.layout.tabs.length ?? 0,
        sessionCount: stateToRestore ? Object.keys(stateToRestore.sessions).length : 0,
      });
      if (stateToRestore) restoreWorkspace(stateToRestore);
      setWorkspaceRestoreStatus(workspaceId, "restored");
      return;
    }

    if (!recoveredFromHmr && getWorkspaceSnapshot(workspaceId) === null) {
      reopenWorkspaceRestore(workspaceId);
    }
    const currentStatus = getWorkspaceRestoreStatus(workspaceId);
    if (currentStatus === "restored") {
      switchDebug("workspace.restore.skipped", {
        workspaceId,
        status: currentStatus,
      });
      return;
    }

    let cancelled = false;
    setWorkspaceRestoreStatus(workspaceId, "loading");
    switchDebug("workspace.restore.start", {
      workspaceId,
      recoveredFromHmr,
    });

    async function runRestore() {
      try {
        let session: any = null;
        if (recoveredFromHmr) {
          const hmrState = getHmrWorkspaceState(workspaceId);
          if (!hmrState) {
            setWorkspaceRestoreStatus(workspaceId, "restored");
            switchDebug("workspace.restore.complete", {
              workspaceId,
              source: "hmr-empty",
            });
            return;
          }
          session = serializeWorkspaceState(
            workspaceId,
            hmrState.activeWorktreePath ?? "",
            hmrState,
          );
        } else {
          session = (await loadSessionFn()) as any;
        }
        if (cancelled) return;

        if (!session) {
          setWorkspaceRestoreStatus(workspaceId, "restored");
          switchDebug("workspace.restore.complete", {
            workspaceId,
            source: "disk-empty",
          });
          return;
        }
        recallLayoutRecords(session);

        const [liveBackendIds, hostBootMs] = await Promise.all([
          Promise.resolve().then(() => listLiveBackendSessionIdsFn()).catch((error: unknown) => {
            console.warn("Restore deferred daemon reconciliation:", error);
            return null;
          }),
          Promise.resolve().then(() => hostBootTimeMsFn()).catch(() => null),
        ]);
        if (cancelled) return;
        switchDebug("workspace.restore.loaded", {
          workspaceId,
          source: recoveredFromHmr ? "hmr" : "disk",
          liveBackendShape: Array.isArray(liveBackendIds)
            ? `array:${liveBackendIds.length}`
            : liveBackendIds === null
              ? "null"
              : typeof liveBackendIds,
        });

        const inventory = await resolveReplacedSessions(workspaceId, session, liveBackendIds, describeTerminal);
        if (cancelled) return;
        const restoredState = deserializeWorkspaceState(workspaceId, session, inventory, { hostBootMs });
        if (cancelled) return;

        const hasRestoredTabs =
          restoredState &&
          (restoredState.layout.tabs.length > 0 ||
            Object.values(restoredState.worktreeLayouts ?? {}).some((l) => l.tabs.length > 0));
        switchDebug("workspace.restore.resolved", {
          workspaceId,
          hasRestoredTabs: Boolean(hasRestoredTabs),
          tabCount: restoredState?.layout.tabs.length ?? 0,
          parkedTabCount: restoredState
            ? Object.values(restoredState.worktreeLayouts ?? {}).reduce(
                (total, layout) => total + layout.tabs.length,
                0,
              )
            : 0,
          sessionCount: restoredState ? Object.keys(restoredState.sessions).length : 0,
        });

        if (hasRestoredTabs) {
          // Disk is only a fallback for a workspace with no live layout yet. Once the mounted
          // store holds tabs, that in-memory layout is authoritative: a late or repeated restore
          // (registration retry, failed-then-retried restore, cancelled load) would otherwise roll
          // it back to whatever was last written and drop every pane created since.
          const live = recoveredFromHmr ? null : getWorkspaceSnapshot(workspaceId);
          if (live && hasAnyTabs(live)) {
            setWorkspaceRestoreStatus(workspaceId, "restored");
            switchDebug("workspace.restore.complete", {
              workspaceId,
              source: "live-layout-kept",
              liveTabCount: live.layout.tabs.length,
              diskTabCount: restoredState.layout.tabs.length,
            });
            return;
          }
          const stateToRestore = recoveredFromHmr
            ? restoredState
            : prepareDiskRestoredState(workspaceId, restoredState);
          if (hasReconnectingLocalSession(stateToRestore)) pendingLocalReconcileWorkspaces.add(workspaceId);
          restoreWorkspace(stateToRestore);
          setWorkspaceRestoreStatus(workspaceId, "restored");
          switchDebug("workspace.restore.complete", {
            workspaceId,
            source: recoveredFromHmr ? "hmr" : "disk",
          });
          return;
        }

        setWorkspaceRestoreStatus(workspaceId, "restored");
        switchDebug("workspace.restore.complete", {
          workspaceId,
          source: "no-tabs",
        });
      } catch (error) {
        if (!cancelled) {
          setWorkspaceRestoreStatus(workspaceId, "failed");
          switchDebug("workspace.restore.error", {
            workspaceId,
            error: String(error),
          });
          console.warn("Session restore on boot skipped:", error);
        }
      }
    }

    void runRestore();

    return () => {
      cancelled = true;
      switchDebug("workspace.restore.cancel", {
        workspaceId,
        status: getWorkspaceRestoreStatus(workspaceId),
      });
      if (getWorkspaceRestoreStatus(workspaceId) === "loading") {
        setWorkspaceRestoreStatus(workspaceId, "idle");
      }
    };
  }, [enabled, workspaceId, recoveredFromHmr, restoreWorkspace, loadSessionFn, listLiveBackendSessionIdsFn, hostBootTimeMsFn]);

  const status = useSyncExternalStore(subscribeRestoreStatus, () => getWorkspaceRestoreStatus(workspaceId));

  useEffect(() => {
    if (enabled && status === "restored") reconcileLocalSessionsRef.current?.();
  }, [enabled, status, workspaceId]);
  return status;
}
