import { isPairedWorkspaceId, isRemoteWorkspaceId } from "./remoteProject";
import { isStandbyBackendSessionId } from "./sessionLifecycle";
import type { TerminalSession } from "./types";
import type { WorkspaceAction, WorkspaceState } from "../state/workspaceStore";

export type ParkedRemoteProject = {
  workspaceId: string;
  target?: { kind: string } | null;
};

export const PARKED_PAIRED_RETRY_INTERVAL_MS = 30_000;

export type ParkedRemoteRecoveryOptions = {
  projects?: readonly ParkedRemoteProject[];
  /** Dynamic project list reader so workspaces added or switched away from after boot are tracked. */
  listProjects?: () => readonly ParkedRemoteProject[];
  isMounted: (workspaceId: string) => boolean;
  getState: (workspaceId: string) => WorkspaceState | null;
  dispatch: (workspaceId: string, action: WorkspaceAction) => void;
  /** Fires whenever any project's snapshot changes, including a project becoming mounted. */
  subscribe: (listener: () => void) => () => void;
  startSsh: (workspaceId: string, sessions: TerminalSession[]) => () => void;
  refreshPaired: (
    workspaceId: string,
    sessionId: string,
    onReady: (session: TerminalSession) => void,
    onCancelled?: () => void,
  ) => () => void;
  /** Delay before retrying a parked paired refresh whose admission timed out ("cancelled"). */
  pairedRetryIntervalMs?: number;
};

function isPairedProject(project: ParkedRemoteProject): boolean {
  return project.target?.kind === "pairedDaemon" || isPairedWorkspaceId(project.workspaceId);
}

/**
 * Reconnects the remote projects that are not on screen.
 *
 * SSH reconciliation and the paired retry admission are normally driven by the mounted project or
 * by an on-screen pane, so after a restart every other remote project stayed "reconnecting" until
 * the user opened it. This starts both for every parked project at launch. SSH reconciliation is
 * handed back the moment its project is mounted, because the mounted store then runs its own.
 */
export function startParkedRemoteRecovery(options: ParkedRemoteRecoveryOptions): () => void {
  const sshStops = new Map<string, () => void>();
  const sshSessionKeys = new Map<string, string>();
  const pairedDisposers = new Map<string, Map<string, () => void>>();
  const pairedRetryTimers = new Map<string, Map<string, ReturnType<typeof setTimeout>>>();
  const disposedWorkspaces = new Set<string>();
  const pairedRetryIntervalMs = options.pairedRetryIntervalMs ?? PARKED_PAIRED_RETRY_INTERVAL_MS;
  const currentProjects = () => options.listProjects?.() ?? options.projects ?? [];
  let stopped = false;
  let syncingSsh = false;
  let sshResyncRequested = false;

  const isSessionStillRecoverable = (workspaceId: string, sessionId: string): boolean => {
    if (stopped || disposedWorkspaces.has(workspaceId) || options.isMounted(workspaceId)) return false;
    const current = options.getState(workspaceId)?.sessions[sessionId];
    if (!current || !current.backendSessionId || isStandbyBackendSessionId(current.backendSessionId)) return false;
    if (current.lifecycle === "exited") return false;
    if (current.recoveryState?.phase === "blocked") return false;
    return current.remoteConnectionState === "reconnecting" || current.remoteConnectionState === "disconnected";
  };

  const clearWorkspacePaired = (workspaceId: string) => {
    const disposers = pairedDisposers.get(workspaceId);
    if (disposers) {
      pairedDisposers.delete(workspaceId);
      for (const dispose of disposers.values()) dispose();
    }
    const timers = pairedRetryTimers.get(workspaceId);
    if (timers) {
      pairedRetryTimers.delete(workspaceId);
      for (const timer of timers.values()) clearTimeout(timer);
    }
  };

  const startPairedRefresh = (workspaceId: string, sessionId: string) => {
    if (!isSessionStillRecoverable(workspaceId, sessionId)) return;
    const expectedBackendId = options.getState(workspaceId)?.sessions[sessionId]?.backendSessionId;
    if (!expectedBackendId) return;
    let disposers = pairedDisposers.get(workspaceId);
    if (!disposers) {
      disposers = new Map();
      pairedDisposers.set(workspaceId, disposers);
    }
    const dispose = options.refreshPaired(
      workspaceId,
      sessionId,
      (ready) => {
        if (stopped || disposedWorkspaces.has(workspaceId) || options.isMounted(workspaceId)) return;
        const current = options.getState(workspaceId);
        const existing = current?.sessions[sessionId];
        if (!current || !existing || existing.backendSessionId !== expectedBackendId) return;
        options.dispatch(workspaceId, {
          type: "RESTORE_WORKSPACE",
          state: { ...current, sessions: { ...current.sessions, [sessionId]: ready } },
        });
      },
      () => {
        if (stopped || disposedWorkspaces.has(workspaceId) || options.isMounted(workspaceId)) return;
        if (pairedRetryIntervalMs <= 0 || !isSessionStillRecoverable(workspaceId, sessionId)) return;
        let timers = pairedRetryTimers.get(workspaceId);
        if (!timers) {
          timers = new Map();
          pairedRetryTimers.set(workspaceId, timers);
        }
        const existing = timers.get(sessionId);
        if (existing) clearTimeout(existing);
        const timer = setTimeout(() => {
          timers?.delete(sessionId);
          startPairedRefresh(workspaceId, sessionId);
        }, pairedRetryIntervalMs);
        timers.set(sessionId, timer);
      },
    );
    disposers.set(sessionId, dispose);
  };

  const syncSshWorkspacesOnce = () => {
    if (stopped) return;
    const activeRemoteIds = new Set<string>();
    for (const project of currentProjects()) {
      const { workspaceId } = project;
      if (!isRemoteWorkspaceId(workspaceId)) continue;
      activeRemoteIds.add(workspaceId);
      if (options.isMounted(workspaceId)) {
        const stop = sshStops.get(workspaceId);
        if (stop) {
          stop();
          sshStops.delete(workspaceId);
        }
        sshSessionKeys.delete(workspaceId);
        continue;
      }
      const sessions = Object.values(options.getState(workspaceId)?.sessions ?? {});
      const live = sessions.filter(
        (session) => isRemoteWorkspaceId(session.workspaceId) && session.lifecycle !== "exited",
      );
      if (live.length === 0) {
        const stop = sshStops.get(workspaceId);
        if (stop) {
          stop();
          sshStops.delete(workspaceId);
        }
        sshSessionKeys.delete(workspaceId);
        continue;
      }
      const key = live
        .map((session) => `${session.id}:${session.backendSessionId ?? ""}`)
        .sort()
        .join("\u0000");
      if (sshSessionKeys.get(workspaceId) === key && sshStops.has(workspaceId)) continue;
      const previous = sshStops.get(workspaceId);
      if (previous) previous();
      sshSessionKeys.set(workspaceId, key);
      sshStops.set(workspaceId, options.startSsh(workspaceId, live));
    }
    for (const [workspaceId, stop] of sshStops) {
      if (activeRemoteIds.has(workspaceId)) continue;
      stop();
      sshStops.delete(workspaceId);
      sshSessionKeys.delete(workspaceId);
    }
  };

  // `startSsh` can change the project's snapshot before it returns its stop function, which notifies
  // the subscription below. Such a nested sync would not see the recovery being started and would
  // start a second one that nothing can stop, so it runs after the current pass instead.
  const syncSshWorkspaces = () => {
    if (syncingSsh) {
      sshResyncRequested = true;
      return;
    }
    syncingSsh = true;
    try {
      do {
        sshResyncRequested = false;
        syncSshWorkspacesOnce();
      } while (sshResyncRequested);
    } finally {
      syncingSsh = false;
    }
  };

  syncSshWorkspaces();

  for (const project of currentProjects()) {
    const { workspaceId } = project;
    if (options.isMounted(workspaceId)) continue;
    if (isRemoteWorkspaceId(workspaceId) || !isPairedProject(project)) continue;
    const sessions = Object.values(options.getState(workspaceId)?.sessions ?? {});
    for (const session of sessions) {
      if (!session.backendSessionId || isStandbyBackendSessionId(session.backendSessionId)) continue;
      if (session.lifecycle === "exited") continue;
      if (session.remoteConnectionState !== "reconnecting" && session.remoteConnectionState !== "disconnected") continue;
      startPairedRefresh(workspaceId, session.id);
    }
  }

  const unsubscribe = options.subscribe(() => {
    for (const workspaceId of [...pairedDisposers.keys(), ...pairedRetryTimers.keys()]) {
      if (!options.isMounted(workspaceId)) continue;
      disposedWorkspaces.add(workspaceId);
      clearWorkspacePaired(workspaceId);
    }
    syncSshWorkspaces();
  });

  return () => {
    if (stopped) return;
    stopped = true;
    unsubscribe();
    for (const workspaceId of [...pairedDisposers.keys(), ...pairedRetryTimers.keys()]) {
      clearWorkspacePaired(workspaceId);
    }
    for (const stop of sshStops.values()) stop();
    sshStops.clear();
    sshSessionKeys.clear();
  };
}
