import { closeTerminal, listTerminalSessions, spawnTerminalDetailed, toIpcError } from "./tauri";
import { isStandbyBackendSessionId } from "./sessionLifecycle";
import { safeRandomUUID } from "./uuid";
import type { SpawnTerminalRequest, SpawnTerminalResult } from "./tauri";
import type { StructuredIpcError, TerminalSession } from "./types";
import { isPairedWorkspaceId, isRemoteWorkspaceId, resolvePairedStartup } from "./remoteProject";
import { isOpenElsewhere } from "./recoveryReasonCopy";
import { closeHeldTerminal, closeUnusedSession } from "./unusedSession";

type RebindAction = {
  type: "REBIND_SESSION_BACKEND";
  sessionId: string;
  backendSessionId: string;
  cwd?: string;
  daemonEpoch?: string | null;
  incarnation?: string | null;
  clearAgent?: boolean;
};

export type ShellReplacementDependencies = {
  getSessions: () => Readonly<Record<string, TerminalSession>>;
  dispatch: (action: RebindAction) => void;
  spawn?: typeof spawnTerminalDetailed;
  close?: (backendSessionId: string) => Promise<void>;
  persist?: (result: SpawnTerminalResult, localSession: TerminalSession) => void | Promise<void>;
  /** Closes the stopped terminal that a restarted SSH pane had last. */
  closeHeld?: typeof closeHeldTerminal;
  createRequestId?: () => string;
  /** Attaches to the terminal the pane should show instead of a new shell; null when there is none. */
  adopt?: (pane: TerminalSession, claim: (backendSessionId: string) => boolean) => Promise<SpawnTerminalResult | null>;
};

/** Closes the shell of a replacement that did not take over, unless it was adopted meanwhile. */
function closeUntakenShell(spawned: SpawnTerminalResult, place: TerminalSession, dependencies: ShellReplacementDependencies): Promise<void> {
  return closeUnusedSession(spawned.sessionId, {
    place,
    getSessions: dependencies.getSessions,
    close: dependencies.close ?? closeTerminal,
  });
}

const inFlightReplacements = new Map<string, Promise<SpawnTerminalResult>>();
/** Running terminals that a replacement is attaching to, so that two panes never take the same one. */
const adopting = new Set<string>();

/** Whether an SSH pane holds no terminal, so that one may run which it does not know. */
function mayHaveUnknownTerminal(session: TerminalSession): boolean {
  return isRemoteWorkspaceId(session.workspaceId) &&
    (session.backendSessionId === null || isStandbyBackendSessionId(session.backendSessionId));
}

function invalidReplacement(message: string): StructuredIpcError {
  return { code: "AGENT_RESUME_INVALID", message };
}

function hasReplaceableBackend(session: TerminalSession): boolean {
  return (
    session.backendSessionId === null ||
    isStandbyBackendSessionId(session.backendSessionId) ||
    session.lifecycle === "exited" ||
    session.lifecycle === "failed" ||
    // A local pane stuck reconnecting (e.g. its PTY died with an OS reboot) offers "Open new shell"
    // as its escape; the retained backend id must not make that escape fail. The old PTY is left
    // untouched: if recovery wins the race, `requireCurrent` sees it rebound and discards the spawn.
    (session.remoteConnectionState === "reconnecting" &&
      !isRemoteWorkspaceId(session.workspaceId) &&
      !isPairedWorkspaceId(session.workspaceId))
  );
}

export type ShellReplacementOptions = {
  clearAgent?: boolean;
  /**
   * Allow replacing an SSH pane from an explicit user escape action (e.g. clicking "Open new
   * shell" / "Replace session" on an SSH outage overlay, or retrying an SSH pane whose initial
   * spawn failed with `backendSessionId === null`). Without this opt-in, SSH panes stay strictly
   * reattach-only unless their backend is confirmed gone (`standby:...`).
   */
  allowSshEscape?: boolean;
};

/**
 * A pane restart replaces the process behind an already-live pane without changing its identity.
 * Unlike `replaceExitedShellSession` it accepts a running session: the caller has already decided
 * that the pane's process should start over (Ctrl+Shift+R or the pane's restart affordance).
 */
export type RestartPaneOptions = ShellReplacementOptions & {
  cols?: number | null;
  rows?: number | null;
  /** Force the new process to start in this directory instead of the session's live CWD. */
  cwd?: string | null;
  /** Startup command for the replacement, e.g. an agent continuation chosen by the user. */
  startup?: SpawnTerminalRequest["startup"];
};

function hasConfirmedGoneBackend(session: TerminalSession): boolean {
  return isStandbyBackendSessionId(session.backendSessionId);
}

function isEscapableSshSession(session: TerminalSession): boolean {
  if (hasConfirmedGoneBackend(session)) return true;
  // Replacing a pane closes its old session, which another device may be using.
  if (session.recoveryState?.phase === "blocked" || isOpenElsewhere(session)) return false;
  if (session.backendSessionId === null) return true;
  if (session.remoteConnectionState === "connected") return false;
  return (
    session.lifecycle === "exited" ||
    session.lifecycle === "failed" ||
    session.remoteAutoRetryPaused === true ||
    session.remoteConnectionState === "reconnecting" ||
    session.remoteConnectionState === "disconnected" ||
    session.remoteConnectionState === "missing" ||
    session.remoteConnectionState === "expired" ||
    session.remoteConnectionState === "legacyLost"
  );
}

/**
 * Whether this pane owns nothing that a new shell would have to take over: no live backend, no
 * unconfirmed SSH target, and a paired pane still knows the host and project it spawns against.
 *
 * The single source of the backend-state half of the {@link replaceExitedShellSession} guard, so the
 * render-time gate and the execution guard can never drift apart.
 */
function isReplaceableShellSession(
  session: TerminalSession | null | undefined,
  options?: ShellReplacementOptions,
): session is TerminalSession {
  if (!session) return false;
  // An SSH pane is replaceable by default once its backend is confirmed gone (standby) or its
  // initial start failed (`startFailed`, which never had a target). A live or merely disconnected
  // SSH target is reattached, never replaced automatically. When the user explicitly takes the SSH
  // overlay escape (`allowSshEscape`), any non-live / non-blocked SSH outage or failed spawn
  // (`backendSessionId === null`) may spawn a fresh shell on that host, while a pane that
  // reconnected in the meantime is still protected from being clobbered.
  if (isRemoteWorkspaceId(session.workspaceId)) {
    if (options?.allowSshEscape === true) return isEscapableSshSession(session);
    return (
      hasReplaceableBackend(session) &&
      (hasConfirmedGoneBackend(session) || session.recoveryState?.phase === "startFailed")
    );
  }
  if (!hasReplaceableBackend(session)) return false;
  // A paired pane spawns on the paired daemon, which needs the project registration that maps the
  // workspace to that host. Without it there is nowhere to start the shell, so the pane keeps its
  // recovery actions and the pane restart affordance instead.
  if (isPairedWorkspaceId(session.workspaceId) && !resolvePairedStartup(session.workspaceId)) return false;
  return true;
}

/**
 * Whether a pane may offer "Open new shell" right now. Mirrors the backend-state half of the
 * {@link replaceExitedShellSession} guard, so a pane that still owns a live backend never paints a
 * button whose only outcome is `AGENT_RESUME_INVALID`. Such a pane keeps its recovery actions
 * (Retry) and the pane restart affordance instead.
 */
export function canReplaceShellSession(session: TerminalSession | null | undefined): boolean {
  return isReplaceableShellSession(session);
}

export function replaceExitedShellSession(
  localSessionId: string,
  dependencies: ShellReplacementDependencies,
  options?: ShellReplacementOptions,
): Promise<SpawnTerminalResult> {
  const existing = inFlightReplacements.get(localSessionId);
  if (existing) return existing;

  const attempt = (async () => {
    const initial = dependencies.getSessions()[localSessionId];
    let spawned: SpawnTerminalResult | null = null;
    const claimed = new Set<string>();
    const claim = (id: string) => {
      if (adopting.has(id)) return false;
      adopting.add(id);
      claimed.add(id);
      return true;
    };
    try {
      const shouldBlockAgent = Boolean(initial?.agentType && !options?.clearAgent);
      const pairedStartup = isPairedWorkspaceId(initial?.workspaceId) && initial ? resolvePairedStartup(initial.workspaceId) : null;
      if (shouldBlockAgent || !isReplaceableShellSession(initial, options)) {
        throw invalidReplacement("Terminal session cannot be replaced with a new shell");
      }
      const requireCurrent = (): TerminalSession => {
        const current = dependencies.getSessions()[localSessionId];
        const shouldBlockCurrentAgent = Boolean(current?.agentType && !options?.clearAgent);
        if (shouldBlockCurrentAgent || current?.workspaceId !== initial.workspaceId || !isReplaceableShellSession(current, options)) {
          throw invalidReplacement("Terminal session changed while opening a new shell");
        }
        return current;
      };
      const adopted = dependencies.adopt && mayHaveUnknownTerminal(initial)
        ? await dependencies.adopt(initial, claim)
        : null;
      // The pane may have changed while the machine was asked.
      requireCurrent();
      const result = adopted ?? (spawned = await (dependencies.spawn ?? spawnTerminalDetailed)({
        workspaceId: initial.workspaceId,
        worktree: initial.worktree,
        cwd: initial.cwd,
        clientRequestId: (dependencies.createRequestId ?? (() => `shell-replacement-${safeRandomUUID()}`))(),
        startup: pairedStartup,
      }));
      let current = requireCurrent();
      await dependencies.persist?.(result, current);
      current = requireCurrent();
      dependencies.dispatch({
        type: "REBIND_SESSION_BACKEND",
        sessionId: localSessionId,
        backendSessionId: result.sessionId,
        cwd: result.session.cwd ?? current.cwd,
        daemonEpoch: result.daemonEpoch,
        ...(result.session.incarnation != null ? { incarnation: result.session.incarnation } : {}),
        clearAgent: options?.clearAgent,
      });
      return result;
    } catch (error) {
      // An adopted terminal was running before this attempt, so only a new shell is closed.
      if (spawned) await closeUntakenShell(spawned, initial, dependencies);
      throw toIpcError(error);
    } finally {
      for (const id of claimed) adopting.delete(id);
    }
  })();

  inFlightReplacements.set(localSessionId, attempt);
  void attempt.finally(() => {
    if (inFlightReplacements.get(localSessionId) === attempt) inFlightReplacements.delete(localSessionId);
  }).catch(() => undefined);
  return attempt;
}

/** Settles once every new shell now being opened in one of these panes took its place or failed; null when none is. */
export function shellReplacementsSettled(localSessionIds: readonly string[]): Promise<unknown> | null {
  const attempts = localSessionIds.flatMap((id) => inFlightReplacements.get(id) ?? []);
  return attempts.length > 0 ? Promise.allSettled(attempts) : null;
}

export function clearShellReplacementInflightForTests(): void {
  inFlightReplacements.clear();
}

/**
 * Restart the process behind a live pane, keeping the pane, its tab and its local session id.
 *
 * The old backend is closed only after the replacement exists, so a failed spawn leaves the pane
 * with its original process (the caller keeps the pane mounted and offers a retry). Agent panes
 * need an explicit choice: `clearAgent` starts a plain shell, while the default keeps the detected
 * agent type so the resumed agent can continue the same provider session.
 *
 * The one exception is continuing the pane's own conversation (`startup.kind === "agentResume"`):
 * the daemon admits that spawn only once the outgoing process no longer claims the provider
 * session, so the old backend is retired first. A failure after that point leaves the pane on its
 * inline restart error with Retry, and the retry spawns against a freed claim.
 */
export function restartPaneSession(
  localSessionId: string,
  dependencies: ShellReplacementDependencies,
  options?: RestartPaneOptions,
): Promise<SpawnTerminalResult> {
  const existing = inFlightReplacements.get(localSessionId);
  if (existing) return existing;

  const attempt = (async () => {
    const initial = dependencies.getSessions()[localSessionId];
    if (!initial) throw invalidReplacement("Terminal session cannot be restarted");
    // A paired pane restarts through its host's daemon, exactly like an exited paired shell does.
    const pairedStartup = isPairedWorkspaceId(initial.workspaceId)
      ? resolvePairedStartup(initial.workspaceId)
      : null;
    if (isPairedWorkspaceId(initial.workspaceId) && !pairedStartup) {
      throw invalidReplacement("Paired workspace is not registered for this machine");
    }

    const previousBackendSessionId = initial.backendSessionId;
    const close = dependencies.close ?? closeTerminal;
    const closePrevious = async () => {
      if (mayHaveUnknownTerminal(initial)) {
        await (dependencies.closeHeld ?? closeHeldTerminal)(initial, dependencies.getSessions, close).catch(() => undefined);
      } else if (previousBackendSessionId) {
        await close(previousBackendSessionId).catch(() => undefined);
      }
    };
    let spawned: SpawnTerminalResult | null = null;
    try {
      const clearAgent = options?.clearAgent === true;
      // Continuing this pane's own agent conversation is a take-over, not a second owner: the
      // daemon refuses a spawn whose provider session is still claimed, and that claim belongs to
      // the process being replaced. Retire the old process first so the replacement can adopt it.
      // A backend that is already gone fails here harmlessly - the daemon prunes dead ownership
      // when it admits the spawn.
      const continuesOwnConversation = options?.startup?.kind === "agentResume";
      if (continuesOwnConversation) await closePrevious();
      spawned = await (dependencies.spawn ?? spawnTerminalDetailed)({
        workspaceId: initial.workspaceId,
        worktree: initial.worktree,
        cwd: options?.cwd ?? initial.cwd,
        cols: options?.cols ?? null,
        rows: options?.rows ?? null,
        clientRequestId: (dependencies.createRequestId ?? (() => `pane-restart-${safeRandomUUID()}`))(),
        startup: options?.startup ?? pairedStartup,
      });
      const requireCurrent = (): TerminalSession => {
        const current = dependencies.getSessions()[localSessionId];
        if (!current || current.workspaceId !== initial.workspaceId) {
          throw invalidReplacement("Terminal session changed while restarting the pane");
        }
        return current;
      };
      let current = requireCurrent();
      await dependencies.persist?.(spawned, current);
      current = requireCurrent();
      dependencies.dispatch({
        type: "REBIND_SESSION_BACKEND",
        sessionId: localSessionId,
        backendSessionId: spawned.sessionId,
        cwd: spawned.session.cwd ?? options?.cwd ?? current.cwd,
        daemonEpoch: spawned.daemonEpoch,
        ...(spawned.session.incarnation != null ? { incarnation: spawned.session.incarnation } : {}),
        clearAgent,
      });
    } catch (error) {
      // Retire only a replacement that never took over. After a resume the original process is
      // already gone, so the pane stays on its inline restart error and Retry spawns a fresh one.
      if (spawned) await closeUntakenShell(spawned, initial, dependencies);
      throw toIpcError(error);
    }

    // The replacement owns the pane now; retire the old process only after the rebind landed.
    // A resume restart already retired it, because the conversation could not have two owners.
    if (options?.startup?.kind !== "agentResume") await closePrevious();
    return spawned;
  })();

  inFlightReplacements.set(localSessionId, attempt);
  void attempt.finally(() => {
    if (inFlightReplacements.get(localSessionId) === attempt) inFlightReplacements.delete(localSessionId);
  }).catch(() => undefined);
  return attempt;
}

export type ReconnectLocalSessionDependencies = {
  getSessions: () => Readonly<Record<string, TerminalSession>>;
  list?: () => Promise<Array<{ sessionId: string; daemonEpoch?: string | null; incarnation?: string | null; worktreePath?: string | null; running?: boolean }>>;
  dispatch: (action: RebindAction) => void;
  persist?: (session: TerminalSession) => void | Promise<void>;
  openNewShell?: (sessionId: string) => Promise<void> | void;
  recover?: (sessionId: string) => Promise<void> | void;
};

export async function reconnectLocalSession(
  sessionId: string,
  dependencies: ReconnectLocalSessionDependencies,
): Promise<void> {
  const session = dependencies.getSessions()[sessionId];
  if (!session) return;

  // Share retained recovery owner with automatic paths when recover dependency is provided
  if (dependencies.recover) {
    await dependencies.recover(sessionId);
    return;
  }

  if (session.backendSessionId) {
    const fresh = () => {
      const current = dependencies.getSessions()[sessionId];
      return Boolean(current && current.backendSessionId === session.backendSessionId &&
        current.incarnation === session.incarnation && current.daemonEpoch === session.daemonEpoch &&
        current.recoveryKey === session.recoveryKey && current.recoveryToken === session.recoveryToken);
    };
    try {
      const liveSummaries = await (dependencies.list ?? listTerminalSessions)();

      // Post-await fence against state change during query
      const currentPostQuery = dependencies.getSessions()[sessionId];
      if (!currentPostQuery || !fresh()) {
        return;
      }

      const live = liveSummaries.find(
        (candidate) => candidate.sessionId === session.backendSessionId && candidate.running !== false,
      );
      if (live) {
        // Reject an observed different incarnation rather than adopt it (identity conflict)
        const liveIncarnation = live.incarnation ?? null;
        const currentIncarnation = currentPostQuery.incarnation ?? null;
        if (!currentIncarnation || !liveIncarnation || currentIncarnation !== liveIncarnation || !live.daemonEpoch) {
          return;
        }

        const daemonEpoch = live.daemonEpoch ?? currentPostQuery.daemonEpoch;
        const incarnation = liveIncarnation ?? currentIncarnation;
        const updatedSession: TerminalSession = {
          ...currentPostQuery,
          lifecycle: "running",
          remoteConnectionState: undefined,
          daemonEpoch,
          ...(incarnation != null ? { incarnation } : {}),
        };

        // Fence before and after persist
        if (!fresh()) return;
        if (dependencies.persist) {
          await dependencies.persist(updatedSession);
        }
        const currentPostPersist = dependencies.getSessions()[sessionId];
        if (!currentPostPersist || !fresh()) {
          return;
        }

        dependencies.dispatch({
          type: "REBIND_SESSION_BACKEND",
          sessionId,
          backendSessionId: session.backendSessionId,
          cwd: currentPostPersist.cwd,
          daemonEpoch,
          ...(incarnation != null ? { incarnation } : {}),
        });
        return;
      }
      // Scoped absence / unknown liveness does NOT permit spawning a replacement shell (INV-1 / Task 3)
      return;
    } catch {
      // Query failure / daemon unreachable is transient uncertainty, NOT permission to spawn a shell
      return;
    }
  }

  // Distinguish historically retained null IDs from genuinely never-created sessions
  const hasHistoricalRecoveryProvenance = Boolean(
    session.recoveryKey != null ||
    session.remoteConnectionState === "reconnecting" ||
    session.reconnectLifecycle != null ||
    session.recoveryToken != null ||
    session.backendUnavailableReason != null
  );
  if (!session.backendSessionId && !hasHistoricalRecoveryProvenance && dependencies.openNewShell) {
    await dependencies.openNewShell(sessionId);
  }
}
