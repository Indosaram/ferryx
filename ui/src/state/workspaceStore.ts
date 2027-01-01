import { canonicalPath as canonicalWorktreeKey } from "./shownPanes";
import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState, useSyncExternalStore } from "react";
import { flushSync } from "react-dom";
import { initialGridFields, measureInitialGeometry, type InitialGeometryTarget, type InitialPtyGrid } from "../lib/initialPtyGeometry";

import {
  activityStateToAgentState,
  combineActivitySummaries,
  summarizeActivities,
  type ActivitySummary,
  type TerminalActivity,
  type TerminalActivityState,
} from "../lib/activity";
import { resolveAgentLogo } from "../lib/agentIcon";
import { backendSessionIdOf, isPairedSessionStale, LOCAL_HOST_ID, sessionAttentionOf, withAttention, type AttentionBySessionId, type SessionAttention } from "../lib/supervisorPanel/sessionAttention";
import { effectiveSessionAttentionGroup, getSessionStatusSnapshot, startSessionStatusStore, subscribeSessionStatusStore, type SessionStatusSnapshot } from "../lib/sessionStatusStore";
import { classifyTerminalTitleActivity, formatTabLabelFromTitle, isBareAgentTitle, normalizeTerminalTitle, parseAgentTitle } from "../lib/agentTitle";
import { onPairedBrowserTitle } from "../lib/pairedBrowserTabs";
import { browserTabIdForBrowserId, closeBrowser, createBrowser, createPopupBrowser, navigateBrowser, onBrowserStateChanged, reloadBrowser, type BrowserReloadOptions, type BrowserSessionCreatedPayload } from "../lib/browserTauri";
import { browserTabNavigation } from "../lib/browserTabNavigation";
import { registerWorktreeBrowserTab } from "../lib/worktreeBrowserBridge";
import { browserStore } from "./browserStore";
import { closeTerminal, describeTerminal, DEFAULT_WORKSPACE_ID, discoverAgentProviderSession, getTerminalCwd, onNativeTerminalAgentState, onNativeTerminalFocus, onNativeTerminalTitle, onPairedCloseRefused, replacementSessionId, retryPaneRestore, spawnTerminal, toIpcError, waitForTerminalExit, type SpawnTerminalRequest } from "../lib/tauri";
import * as tauriIpc from "../lib/tauri";
import { onAgentSpawned, type AgentSpawnedEvent } from "../lib/agentSpawned";
import { ensureTerminalEvents, terminalEventBus } from "../lib/terminalEvents";
import { isAbsoluteTerminalCwd } from "../lib/terminalCwd";
import { switchDebug } from "../lib/switchDebug";
import { recordDispatch } from "../lib/perfCounters";
import { planWorktreeSessionAdoption } from "./orphanAdoption";
import { TimeoutError, withTimeout } from "../lib/withTimeout";
import { closeUnusedSession, hasSharedTerminals, readSharedLayout, type SessionPlace } from "../lib/unusedSession";
import { isPairedProxySessionId, isPairedWorkspaceId, isRemoteWorkspaceId, resolvePairedStartup } from "../lib/remoteProject";
import { isPaneEnded, isRemoteSessionGoneCode, OWNER_ENDED_REASON } from "../lib/paneContinuity";
import { createStandbyBackendSessionId, isStandbyBackendSessionId, REMOTE_SESSION_GONE_REASON } from "../lib/sessionLifecycle";
import { groupProjects, repoFolderName } from "../lib/projectGrouping";
import { hasValidProjectTarget, projectRootWorktree } from "../lib/projectIdentity";
import { getCachedSshHosts } from "../lib/sshHosts";
import { listedProjects } from "../lib/effectiveProjects";
import { askAboutLastSession, SSH_PAUSED_PROBE_INTERVAL_MS, startSshRecovery, type LastSessionAnswer } from "../lib/sshRecovery";
import { LAST_SESSION_ASKED, spawnFailureReason, TERMINAL_UNCONFIRMED } from "../lib/recoveryReasonCopy";
import { canCaptureAuthoritativeProviderSession, continuationOutcomeUnknown, continuationUnknownHeld, holdContinuationUnknown, isAgentReplacement, isEngineAgentType, isIdentityCorrection } from "../lib/agentResume";
import { getAgentReconnectAffordance } from "../lib/agentResumeAffordance";
import { beginConversationAttempt } from "../lib/agentReconnect";
import { getNativeWindowFocused } from "../lib/nativeWindowFocus";
import {
  getAttentionSnapshot,
  overlayAttentionOnPaneActivity,
  overlayAttentionOnTabSummaries,
  overlayAttentionOnUnmountedSession,
  overlayAttentionOnWorktreeSummaries,
  selectAttentionByBackendSessionId,
  subscribeAttentionSnapshot,
} from "../lib/attentionStore";
import type { AttentionItem, AttentionSnapshot } from "../lib/attentionTypes";
import { owningBackendSessionId, pairedSessionOwnersVersion, subscribePairedSessionOwners } from "../lib/pairedSessionOwners";
import { worktreeActivityKey } from "../components/sidebar/sidebarModel";
import type { AttentionGroup, FleetSession } from "../lib/supervisorPanel/contract";
import { listFilePreviewIds, releaseFilePreview, retainFilePreview } from "../lib/filePreviewTabRegistry";
import type { FilePreviewOpenRequest, FilePreviewSource } from "../lib/filePreviewTypes";
import {
  LocalSplitLifecycle,
  localSplitIntent,
  registerLocalSplit,
  unregisterLocalSplit,
  cancelLocalSplit,
  hasLocalSplit,
  type LocalSplitSession,
} from "../lib/localSplitLifecycle";
import {
  createBrowserPaneContent,
  createTerminalPaneContent,
  isManagedBranchPrefix,
  isTerminalTab,
  worktreeIdentity,
} from "../lib/types";
import { declaredLaneLifecycleTransport, foldTabPin, importLocalWorktreeOrderOnce, isLaneLifecycleModel, LANE_LIFECYCLE_UNDO_MS, listedLaneIdentity, loadWorktreeOrder, localWorktreeOrderImported, persistLaneOrder, persistWorktreeOrder, persistWorktreeOrderFallback, QUALIFIED_LANE_KEY_FORMAT, subscribeSidebarPersistence, worktreeLifecycleIdentity, type LaneLifecycleAction, type LaneLifecycleModel, type LaneLifecycleState, type LaneOwner, type LaneOwnerOf, type LanePullRequestView, type ListedLaneIdentity, type WorktreeOrder } from "../lib/sidebarPersistence";
import { classifyWorktreeOrderError, clearRejectedWorktreeOrderOutboxEntry, createOutboxEntry, loadWorktreeOrderOutbox, projectOutboxEntry, readWorktreeOrderOutboxEntry, removeWorktreeOrderOutboxEntryIfMatches, subscribeWorktreeOrderOutbox, updateWorktreeOrderOutboxEntryIfMatches, withWorktreeOrderFlushLock, writeWorktreeOrderOutboxEntry, type PendingWorktreeOrderEntry, type WorktreeOrderOutboxMap, type WorktreeReorderIntent } from "../lib/worktreeOrderOutbox";
import { deduplicateSidebarProjects } from "../components/sidebar/sidebarDedup";
import { laneOwnerLookup, laneOwnersOf, selfMachineId as defaultSelfMachineId } from "../lib/accountProjectIdentity";
import { ACCOUNT_SESSION_CHANGED_EVENT, getStoredAccountSessionToken } from "../remote/accountSession";
import { isPrimaryWindow } from "../lib/windowIdentity";
import { remoteHostStore } from "./remoteHostStore";
import { toastError } from "../lib/toastError";
import type {
  AgentProviderSession,
  AgentBlockedKind,
  AgentOutcome,
  AgentStateSource,
  ActiveAgent,
  BrowserState,
  BrowserTab,
  ExitReason,
  LayoutState,
  TabPaneLayout,
  PaneContent,
  ReconnectLifecycle,
  RegisteredProject,
  StructuredIpcError,
  TerminalLifecycle,
  TerminalLifecyclePayload,
  FileTab,
  RemoteBrowserTab,
  RemoteDesktopTab,
  MailTab,
  SessionRecoveryState,
  TerminalSession,
  TerminalSessionList,
  TerminalSessionSummary,
  TerminalTab,
  WorkspaceTab,
  Worktree,
  WorktreeIdentity,
} from "../lib/types";
import { settledWithin } from "./layoutSync";
import { createLayoutState, createTabForPaneContent, getFocusedGroupId, getGroupForTab, getTabsForGroup, layoutReducer, pruneTabWithoutSessions } from "./layout";
import { collectLeafIds, type PaneDirection, type PaneView, type ResolvedSeam } from "./paneTree";
import { paneExecutionModesEqual, resolvePaneExecutionMode, type PaneExecutionMode } from "../lib/paneExecutionMode";
import { moveTabIntoPaneSplit } from "./tabPaneDrop";
import { hasRecentObservationInteraction } from "../lib/observationInteraction";
import { planLocalPaneUpdate, type LocalPaneRow, type NamedReplacement } from "../lib/localPaneRebind";
import { formatRecoveryKey, RecoveryScheduler, type AuthorityCorrectionReceipt, type RecoveryClock } from "../lib/sessionRecovery";

const LAST_TAB_EXIT_TIMEOUT_MS = 5_000;
/** The block reasons `retry_owned` can report from a paired owner, verbatim from the daemon. */
const PAIRED_BLOCK_REASONS = [
  "SESSION_EXPIRED", "SESSION_NOT_FOUND", "STALE_EPOCH", "CONTROL_CONFLICT", "STALE_GENERATION",
  "PAIRED_HOST_STALE_GENERATION", "PAIRED_HOST_UNAUTHORIZED", "UNAUTHORIZED", "PERMISSION_DENIED",
  "PAIRED_HOST_WRONG_MACHINE", "PAIRED_HOST_INVALID_RESPONSE", "PAIRED_HOST_MIGRATION_PENDING",
  "UNSUPPORTED_PROTOCOL", "PAIRED_PROXY_BLOCKED",
] as const;
/** A block reason this build can name itself. */
export type KnownLocalRecoveryBlockReason = "identity_conflict" | (typeof PAIRED_BLOCK_REASONS)[number];
/**
 * A block reason the pane shows. The known names keep autocomplete and typo checking, while
 * `string & {}` admits a code a newer owner reports so the UI can display it without a release.
 */
export type LocalRecoveryBlockReason = KnownLocalRecoveryBlockReason | (string & {});
export type LocalRecoveryAdmissionResult =
  | { kind: "pending" }
  | { kind: "ready"; session: TerminalSession }
  | { kind: "blocked"; reason: LocalRecoveryBlockReason }
  | { kind: "exited" }
  /** The session now carries its owner's current identity; the pane re-attaches under that binding. */
  | { kind: "rebound" }
  | { kind: "cancelled" };
/**
 * Map an owner's raw block code onto a block reason. A code this build does not know is still a
 * real failure, so it keeps its own name rather than collapsing into `identity_conflict`; the
 * pane shows whatever it is given. Only an absent or blank code is a genuine identity mismatch.
 */
export function localRecoveryBlockReason(code: string | null | undefined): LocalRecoveryBlockReason {
  const trimmed = code?.trim() ?? "";
  return trimmed === "" ? "identity_conflict" : trimmed;
}
type LocalRecoveryOwner = { workspaceId: string; sessionId: string; captured: TerminalSession;
  scheduler: RecoveryScheduler; admitting: boolean; requesters: Set<(result: LocalRecoveryAdmissionResult) => void> };
const localRecoveryOwners = new Map<string, LocalRecoveryOwner>();
const localRecoveryReceipts = new Map<string, Map<string, TerminalSession>>();
function hasPendingLocalSplit(session: TerminalSession | undefined | null): boolean {
  const intent = localSplitIntent(session);
  return Boolean(intent && (!intent.ready || intent.cancelRequested));
}
function matchesLocalRecoveryReceipt(current: TerminalSession | undefined, receipt: TerminalSession): boolean {
  return Boolean(current && current.id === receipt.id && current.workspaceId === receipt.workspaceId &&
    current.backendSessionId === receipt.backendSessionId && current.incarnation === receipt.incarnation &&
    current.daemonEpoch === receipt.daemonEpoch && current.recoveryKey === receipt.recoveryKey &&
    current.recoveryToken === receipt.recoveryToken && current.lifecycle === "running" &&
    current.reconnectLifecycle === "idle" && current.remoteConnectionState === receipt.remoteConnectionState &&
    !current.backendUnavailableReason && !current.reconnectError && !hasPendingLocalSplit(current));
}
const localRecoveryAdmissions = new Map<string, (action: WorkspaceAction) => void>();
let persistLocalRecovery: ((workspaceId: string, state: WorkspaceState, current: () => boolean) => Promise<void>) | undefined;
let localRecoveryClock: RecoveryClock | undefined;
let reconcilingLocalRecovery = false;

export function setLocalRecoveryClockForTests(clock?: RecoveryClock): void {
  localRecoveryClock = clock;
}

export function resetLocalRecoveryForTests(): void {
  for (const owner of localRecoveryOwners.values()) owner.scheduler.dispose();
  localRecoveryOwners.clear();
  localRecoveryReceipts.clear();
  localRecoveryAdmissions.clear();
  persistLocalRecovery = undefined;
  localRecoveryClock = undefined;
  reconcilingLocalRecovery = false;
}

if (import.meta.hot) import.meta.hot.dispose(() => resetLocalRecoveryForTests());

export function setLocalRecoveryPersistence(persist: typeof persistLocalRecovery): void {
  persistLocalRecovery = persist;
  reconcileLoadedLocalRecovery();
}

function applyLocalRecovery(workspaceId: string, action: WorkspaceAction): void {
  const admission = localRecoveryAdmissions.get(workspaceId);
  const snapshot = getWorkspaceSnapshot(workspaceId);
  if (!snapshot) return;
  const next = workspaceReducer(snapshot, action);
  setHmrWorkspaceState(workspaceId, next);
  setWorkspaceSnapshot(workspaceId, next);
  admission?.(action);
}

export function wakeLocalSessionRecovery(workspaceId: string, sessionId?: string): void {
  if (sessionId) {
    const snapshot = getWorkspaceSnapshot(workspaceId);
    const session = snapshot?.sessions[sessionId];
    if (!session || session.lifecycle === "exited" || session.backendUnavailableReason === "identity_conflict" ||
      session.reconnectError?.code === "IDENTITY_CONFLICT" ||
      (session.remoteConnectionState !== "reconnecting" && session.remoteConnectionState !== "disconnected")) return;
    if (snapshot && session && !isPairedWorkspaceId(workspaceId) && !isRemoteWorkspaceId(workspaceId) && session.backendSessionId) {
      setWorkspaceSnapshot(workspaceId, { ...snapshot, sessions: { ...snapshot.sessions,
        [sessionId]: { ...session, remoteConnectionState: "reconnecting" },
      } });
    }
  }
  reconcileLoadedLocalRecovery();
  for (const owner of localRecoveryOwners.values()) {
    if (owner.workspaceId === workspaceId && (!sessionId || owner.sessionId === sessionId) &&
      getWorkspaceSnapshot(workspaceId)?.sessions[owner.sessionId]?.backendUnavailableReason !== "identity_conflict") owner.scheduler.wake();
  }
}

export function requestLocalRecoveryAdmission(workspaceId: string, frontendSessionId: string,
  revalidate: boolean, onResult: (result: LocalRecoveryAdmissionResult) => void): () => void {
  const snapshot = getWorkspaceSnapshot(workspaceId);
  const retained = snapshot?.sessions[frontendSessionId];
  if (!retained || isRemoteWorkspaceId(workspaceId) || isPairedWorkspaceId(workspaceId)) {
    onResult({ kind: "cancelled" }); return () => {};
  }
  if (retained.lifecycle === "exited") {
    onResult({ kind: "exited" }); return () => {};
  }
  if (!retained.backendSessionId) {
    onResult({ kind: "cancelled" }); return () => {};
  }
  if (!revalidate && (retained.backendUnavailableReason === "identity_conflict" || retained.reconnectError?.code === "IDENTITY_CONFLICT")) {
    if (retained.remoteConnectionState === "reconnecting") {
      const snap = getWorkspaceSnapshot(workspaceId);
      if (snap?.sessions[frontendSessionId]) {
        reconcilingLocalRecovery = true;
        try {
          setWorkspaceSnapshot(workspaceId, {
            ...snap,
            sessions: {
              ...snap.sessions,
              [frontendSessionId]: { ...snap.sessions[frontendSessionId], remoteConnectionState: undefined },
            },
          });
        } finally {
          reconcilingLocalRecovery = false;
        }
      }
    }
    onResult({ kind: "blocked", reason: "identity_conflict" }); return () => {};
  }
  const receipt = localRecoveryReceipts.get(workspaceId)?.get(frontendSessionId);
  if (!revalidate && receipt && matchesLocalRecoveryReceipt(retained, receipt)) {
    onResult({ kind: "ready", session: retained }); return () => {};
  }
  let live = true;
  let owner: LocalRecoveryOwner | undefined;
  let unsubscribe = () => {};
  const finish = (result: LocalRecoveryAdmissionResult) => {
    if (!live) return;
    live = false; owner?.requesters.delete(finish); unsubscribe(); onResult(result);
  };
  const join = (candidate: LocalRecoveryOwner) => {
    if (!live || candidate.workspaceId !== workspaceId || candidate.sessionId !== frontendSessionId) return;
    owner = candidate; owner.requesters.add(finish);
  };
  unsubscribe = subscribeWorkspaceSnapshots(() => {
    if (!live || owner?.admitting) return;
    const current = getWorkspaceSnapshot(workspaceId)?.sessions[frontendSessionId];
    const expected = owner?.captured ?? retained;
    if (!current || current.backendSessionId !== expected.backendSessionId || current.incarnation !== expected.incarnation ||
      current.daemonEpoch !== expected.daemonEpoch || current.recoveryKey !== expected.recoveryKey ||
      current.recoveryToken !== expected.recoveryToken) finish({ kind: "cancelled" });
    else if (current.lifecycle === "exited") finish({ kind: "exited" });
  });
  onResult({ kind: "pending" });
  const key = JSON.stringify([workspaceId, formatRecoveryKey({ kind: "local", frontendSessionId,
    backendSessionId: retained.backendSessionId, expectedIncarnation: retained.incarnation })]);
  const existing = localRecoveryOwners.get(key);
  if (existing) {
    join(existing);
    if (revalidate && existing.scheduler.getPhase() === "blocked") {
      const capturedOwner = existing;
      const capturedToken = existing.scheduler.getToken();
      const capturedKey = existing.scheduler.getIdentityKey();
      void (async () => {
        try {
          const details = await describeTerminal(retained.backendSessionId!);
          if (!live) return;
          const currentTarget = getWorkspaceSnapshot(workspaceId)?.sessions[frontendSessionId];
          const ownerStillValid =
            localRecoveryOwners.get(key) === capturedOwner &&
            capturedOwner.scheduler.getToken() === capturedToken &&
            capturedOwner.scheduler.getIdentityKey() === capturedKey &&
            capturedOwner.scheduler.getPhase() === "blocked" &&
            Boolean(
              currentTarget &&
              currentTarget.backendSessionId === retained.backendSessionId &&
              currentTarget.incarnation === retained.incarnation &&
              currentTarget.daemonEpoch === retained.daemonEpoch &&
              currentTarget.recoveryKey === retained.recoveryKey &&
              currentTarget.recoveryToken === retained.recoveryToken &&
              currentTarget.lifecycle !== "exited"
            );
          if (!ownerStillValid) {
            finish({ kind: "cancelled" });
            return;
          }
          const authority = details?.recoveryAuthority;
          const resolvedDaemonEpoch = details?.daemonEpoch ?? authority?.daemonEpoch;
          const isAffirmativeOriginal = Boolean(
            details &&
            details.sessionId === retained.backendSessionId &&
            details.running &&
            resolvedDaemonEpoch &&
            retained.incarnation &&
            details.incarnation === retained.incarnation &&
            authority?.status === "running" &&
            authority.incarnation === retained.incarnation &&
            authority.daemonEpoch === resolvedDaemonEpoch
          );
          if (isAffirmativeOriginal) {
            const proof: AuthorityCorrectionReceipt = {
              currentToken: capturedToken,
              currentIdentityKey: capturedKey,
              revalidatedIdentity: {
                kind: "local",
                frontendSessionId,
                backendSessionId: retained.backendSessionId!,
                expectedIncarnation: retained.incarnation,
              },
              clearedConflict: true,
            };
            const unblocked = capturedOwner.scheduler.retryExplicit(proof);
            if (!unblocked) {
              const currentSnapshot = getWorkspaceSnapshot(workspaceId);
              const current = currentSnapshot?.sessions[frontendSessionId];
              if (currentSnapshot && current && current.remoteConnectionState === "reconnecting") {
                reconcilingLocalRecovery = true;
                try {
                  setWorkspaceSnapshot(workspaceId, {
                    ...currentSnapshot,
                    sessions: {
                      ...currentSnapshot.sessions,
                      [frontendSessionId]: { ...current, remoteConnectionState: undefined, backendUnavailableReason: "identity_conflict" },
                    },
                  });
                } finally {
                  reconcilingLocalRecovery = false;
                }
              }
              finish({ kind: "blocked", reason: "identity_conflict" });
            }
          } else {
            const currentSnapshot = getWorkspaceSnapshot(workspaceId);
            const current = currentSnapshot?.sessions[frontendSessionId];
            if (currentSnapshot && current && current.remoteConnectionState === "reconnecting") {
              reconcilingLocalRecovery = true;
              try {
                setWorkspaceSnapshot(workspaceId, {
                  ...currentSnapshot,
                  sessions: {
                    ...currentSnapshot.sessions,
                    [frontendSessionId]: { ...current, remoteConnectionState: undefined, backendUnavailableReason: "identity_conflict" },
                  },
                });
              } finally {
                reconcilingLocalRecovery = false;
              }
            }
            finish({ kind: "blocked", reason: "identity_conflict" });
          }
        } catch {
          if (live) finish({ kind: "blocked", reason: "identity_conflict" });
        }
      })();
    } else {
      existing.scheduler.wake();
    }
  }
  else {
    if (!persistLocalRecovery || hasPendingLocalSplit(retained)) { finish({ kind: "cancelled" }); return () => {}; }
    if (revalidate && (retained.backendUnavailableReason === "identity_conflict" || retained.reconnectError?.code === "IDENTITY_CONFLICT")) {
      void (async () => {
        try {
          const details = await describeTerminal(retained.backendSessionId!);
          if (!live) return;
          const currentSnapshot = getWorkspaceSnapshot(workspaceId);
          const currentTarget = currentSnapshot?.sessions[frontendSessionId];
          if (!currentSnapshot || !currentTarget) {
            finish({ kind: "cancelled" });
            return;
          }
          const targetStillMatches =
            currentTarget.backendSessionId === retained.backendSessionId &&
            currentTarget.incarnation === retained.incarnation &&
            currentTarget.daemonEpoch === retained.daemonEpoch &&
            currentTarget.recoveryKey === retained.recoveryKey &&
            currentTarget.recoveryToken === retained.recoveryToken &&
            currentTarget.lifecycle !== "exited";
          if (!targetStillMatches) {
            finish({ kind: "cancelled" });
            return;
          }
          const authority = details?.recoveryAuthority;
          const resolvedDaemonEpoch = details?.daemonEpoch ?? authority?.daemonEpoch;
          const isAffirmativeOriginal = Boolean(
            details &&
            details.sessionId === retained.backendSessionId &&
            details.running &&
            resolvedDaemonEpoch &&
            retained.incarnation &&
            details.incarnation === retained.incarnation &&
            authority?.status === "running" &&
            authority.incarnation === retained.incarnation &&
            authority.daemonEpoch === resolvedDaemonEpoch
          );
          if (isAffirmativeOriginal) {
            reconcilingLocalRecovery = true;
            try {
              setWorkspaceSnapshot(workspaceId, {
                ...currentSnapshot,
                sessions: {
                  ...currentSnapshot.sessions,
                  [frontendSessionId]: {
                    ...currentTarget,
                    remoteConnectionState: "reconnecting",
                    backendUnavailableReason: null,
                    reconnectError: undefined,
                  },
                },
              });
            } finally {
              reconcilingLocalRecovery = false;
            }
            reconcileLoadedLocalRecovery(join);
          } else {
            reconcilingLocalRecovery = true;
            try {
              if (currentTarget.remoteConnectionState === "reconnecting") {
                setWorkspaceSnapshot(workspaceId, {
                  ...currentSnapshot,
                  sessions: {
                    ...currentSnapshot.sessions,
                    [frontendSessionId]: { ...currentTarget, remoteConnectionState: undefined, backendUnavailableReason: "identity_conflict" },
                  },
                });
              }
            } finally {
              reconcilingLocalRecovery = false;
            }
            finish({ kind: "blocked", reason: "identity_conflict" });
          }
        } catch {
          if (live) {
            const currentSnapshot = getWorkspaceSnapshot(workspaceId);
            const currentTarget = currentSnapshot?.sessions[frontendSessionId];
            if (currentSnapshot && currentTarget && currentTarget.remoteConnectionState === "reconnecting") {
              reconcilingLocalRecovery = true;
              try {
                setWorkspaceSnapshot(workspaceId, {
                  ...currentSnapshot,
                  sessions: {
                    ...currentSnapshot.sessions,
                    [frontendSessionId]: { ...currentTarget, remoteConnectionState: undefined, backendUnavailableReason: "identity_conflict" },
                  },
                });
              } finally {
                reconcilingLocalRecovery = false;
              }
            }
            finish({ kind: "blocked", reason: "identity_conflict" });
          }
        }
      })();
      return () => { if (!live) return; live = false; owner?.requesters.delete(finish); unsubscribe(); };
    }
    reconcilingLocalRecovery = true;
    try {
      const currentSnapshot = getWorkspaceSnapshot(workspaceId) ?? snapshot!;
      const currentTarget = currentSnapshot.sessions[frontendSessionId] ?? retained;
      setWorkspaceSnapshot(workspaceId, { ...currentSnapshot, sessions: { ...currentSnapshot.sessions,
        [frontendSessionId]: { ...currentTarget, remoteConnectionState: "reconnecting" } } });
    } finally { reconcilingLocalRecovery = false; }
    reconcileLoadedLocalRecovery(join);
  }
  return () => { if (!live) return; live = false; owner?.requesters.delete(finish); unsubscribe(); };
}

/**
 * Applies the daemon's session rows to every loaded local workspace, open or parked, so a restored
 * pane moves to its new session without being viewed.
 */
function followLocalPaneRows(rows: readonly LocalPaneRow[], named?: NamedReplacement): void {
  for (const [workspaceId, state] of listWorkspaceSnapshots()) {
    if (isRemoteWorkspaceId(workspaceId) || isPairedWorkspaceId(workspaceId)) continue;
    let changed = false;
    for (const session of Object.values(state.sessions)) {
      const action = planLocalPaneUpdate(session, rows, named);
      if (!action) continue;
      applyLocalRecovery(workspaceId, action);
      changed = true;
    }
    const next = getWorkspaceSnapshot(workspaceId);
    if (!changed || !next || !persistLocalRecovery) continue;
    void persistLocalRecovery(workspaceId, next, () => getWorkspaceSnapshot(workspaceId) === next)
      // A newer state replaced this one and is saved by its own writer.
      .catch((error: unknown) => switchDebug("pane.rebind.persist-skipped", { workspaceId, error: String(error) }));
  }
}

async function listLocalPaneRows(): Promise<readonly LocalPaneRow[]> {
  const list = optionalTauriFn("listTerminalSessions") as WorkspaceServices["listTerminalSessions"];
  return (await list?.()) ?? [];
}

/** Moves every local pane to the session the daemon's rows name for it now. */
export async function followLocalPanes(): Promise<void> {
  followLocalPaneRows(await listLocalPaneRows());
}

const localPaneRetries = new Map<string, Promise<void>>();

/** The user's Retry of a failed or interrupted local pane; repeated clicks share one request. */
export function retryLocalPaneRestore(sessionId: string): Promise<void> {
  let retry = localPaneRetries.get(sessionId);
  if (!retry) {
    retry = retryPaneRestore(sessionId)
      .then(followLocalPanes)
      .finally(() => localPaneRetries.delete(sessionId));
    localPaneRetries.set(sessionId, retry);
  }
  return retry;
}

function reconcileLoadedLocalRecovery(join?: (owner: LocalRecoveryOwner) => void): void {
  if (reconcilingLocalRecovery) return;
  if (!persistLocalRecovery && localRecoveryOwners.size === 0 && localRecoveryReceipts.size === 0) return;
  reconcilingLocalRecovery = true;
  try {
    if (localRecoveryReceipts.size > 0) {
      for (const [workspaceId, receipts] of localRecoveryReceipts) {
        const sessions = getWorkspaceSnapshot(workspaceId)?.sessions;
        for (const [sessionId, receipt] of receipts) {
          if (!matchesLocalRecoveryReceipt(sessions?.[sessionId], receipt)) receipts.delete(sessionId);
        }
        if (!receipts.size) localRecoveryReceipts.delete(workspaceId);
      }
    }
    if (localRecoveryOwners.size > 0) {
      for (const [key, owner] of localRecoveryOwners) {
        const current = getWorkspaceSnapshot(owner.workspaceId)?.sessions[owner.sessionId];
        if (owner.admitting) continue;
        if (!current || current.backendSessionId !== owner.captured.backendSessionId ||
            current.incarnation !== owner.captured.incarnation || current.daemonEpoch !== owner.captured.daemonEpoch ||
            current.recoveryKey !== owner.captured.recoveryKey || current.recoveryToken !== owner.captured.recoveryToken ||
            current.lifecycle === "exited") {
          for (const requester of [...owner.requesters]) requester(current?.lifecycle === "exited" ? { kind: "exited" } : { kind: "cancelled" });
          owner.scheduler.dispose();
          localRecoveryOwners.delete(key);
        }
      }
    }
    if (!persistLocalRecovery) return;
    for (const [workspaceId, state] of listWorkspaceSnapshots()) {
      if (isRemoteWorkspaceId(workspaceId) || isPairedWorkspaceId(workspaceId)) continue;
      for (const sessionId in state.sessions) {
        const session = state.sessions[sessionId];
        if (!session || (session.remoteConnectionState !== "reconnecting" && session.remoteConnectionState !== "disconnected")) continue;
        if (!session.backendSessionId || hasPendingLocalSplit(session) || session.lifecycle === "exited" ||
            session.backendUnavailableReason === "identity_conflict" || session.reconnectError?.code === "IDENTITY_CONFLICT") continue;
        const identity = { kind: "local" as const, frontendSessionId: session.id,
          backendSessionId: session.backendSessionId, expectedIncarnation: session.incarnation };
        const key = JSON.stringify([workspaceId, formatRecoveryKey(identity)]);
        if (localRecoveryOwners.has(key)) continue;
        const owner: LocalRecoveryOwner = { workspaceId, sessionId: session.id, captured: session,
          scheduler: null! as RecoveryScheduler, admitting: false, requesters: new Set() };
        // Consecutive daemon answers that the backend does not exist. The canonical daemon answers
        // `session_not_found` only after consulting its own registry and every legacy route
        // (an unreachable predecessor answers `owner_unavailable` instead), so this is positive
        // absence, not a transport outage. Two answers in a row absorb a handover-adoption race.
        let absentStreak = 0;
        // Both transport-loss states use this single owner and its bounded exponential backoff.
        // Only retryable outcomes loop; blocked must not retry with stale authority or identity.
        owner.scheduler = new RecoveryScheduler({ identity, clock: localRecoveryClock, attemptAction: async (attempt) => {
          const before = getWorkspaceSnapshot(workspaceId)?.sessions[session.id];
          if (!before || before.backendSessionId !== owner.captured.backendSessionId ||
              before.incarnation !== owner.captured.incarnation || before.daemonEpoch !== owner.captured.daemonEpoch ||
              before.recoveryKey !== owner.captured.recoveryKey || before.recoveryToken !== owner.captured.recoveryToken) return { kind: "cancelled" };
          const admissionKey = formatRecoveryKey(identity);
          const admissionToken = attempt.token;
          // Expect our own publication before synchronous snapshot listeners run. An
          // external replacement still differs from this captured admission identity.
          owner.captured = { ...before, recoveryKey: admissionKey, recoveryToken: admissionToken };
          owner.admitting = true;
          try {
            applyLocalRecovery(workspaceId, { type: "LOCAL_RECOVERY_ATTEMPT", sessionId: session.id, key: admissionKey, token: admissionToken });
          } finally {
            owner.admitting = false;
          }
          const fresh = () => {
            const current = getWorkspaceSnapshot(workspaceId)?.sessions[session.id];
            return !attempt.isCancelled() && localRecoveryOwners.get(key) === owner && Boolean(current &&
              current.backendSessionId === session.backendSessionId && current.incarnation === session.incarnation &&
              current.daemonEpoch === owner.captured.daemonEpoch &&
              current.lifecycle !== "exited" &&
              current.recoveryKey === admissionKey && current.recoveryToken === admissionToken);
          };
          if (!fresh()) return { kind: "cancelled" };
          // A pane first seen while the daemon was still restoring it has no incarnation to
          // compare yet: the daemon's rows say when it started, or why it did not.
          if (before.continuity?.state === "restoring") {
            const rows = await listLocalPaneRows();
            if (!fresh()) return { kind: "cancelled" };
            followLocalPaneRows(rows);
            if (!fresh()) return { kind: "cancelled" };
            if (getWorkspaceSnapshot(workspaceId)?.sessions[session.id]?.continuity?.state === "restoring") {
              absentStreak = 0;
              return { kind: "retryable", reason: "owner_unknown" };
            }
          }
          let details: Awaited<ReturnType<typeof describeTerminal>>;
          try {
            details = await describeTerminal(session.backendSessionId!);
          } catch (error) {
            if (!fresh()) return { kind: "cancelled" };
            const replacement = replacementSessionId(error);
            if (replacement || isConfirmedLocalAbsence(error)) {
              const rows = await listLocalPaneRows();
              if (!fresh()) return { kind: "cancelled" };
              followLocalPaneRows(rows, replacement ? { from: session.backendSessionId!, to: replacement } : undefined);
              if (!fresh()) return { kind: "cancelled" };
              const continuity = getWorkspaceSnapshot(workspaceId)?.sessions[session.id]?.continuity;
              // The daemon is still bringing this pane back: neither absent nor to be replaced.
              if (replacement || continuity?.state === "restoring") {
                absentStreak = 0;
                if (continuity?.state !== "restoring") {
                  applyLocalRecovery(workspaceId, { type: "PANE_CONTINUITY", sessionId: session.id,
                    backendSessionId: session.backendSessionId, continuity: { state: "restoring", owned: true },
                    reconnecting: true });
                }
                return { kind: "retryable", reason: "owner_unknown", error };
              }
            }
            if (!isConfirmedLocalAbsence(error)) { absentStreak = 0; throw error; }
            absentStreak += 1;
            if (absentStreak < LOCAL_ABSENCE_CONFIRMATIONS) return { kind: "retryable", reason: "owner_unknown", error };
            applyLocalRecovery(workspaceId, { type: "SESSION_CONFIRMED_ABSENT", sessionId: session.id,
              backendSessionId: session.backendSessionId!, key: admissionKey, token: admissionToken });
            return getWorkspaceSnapshot(workspaceId)?.sessions[session.id]?.lifecycle === "exited"
              ? { kind: "exited" } : { kind: "cancelled" };
          }
          absentStreak = 0;
          if (!fresh()) return { kind: "cancelled" };
          if (!details || details.sessionId !== session.backendSessionId || details.isPairedProxy) return { kind: "retryable", reason: "owner_unknown" };
          // The daemon keeps this pane but has no process for it: show why and offer Retry.
          if (!details.running && (details.continuity?.state === "failed" || details.continuity?.state === "interrupted")) {
            applyLocalRecovery(workspaceId, { type: "PANE_CONTINUITY", sessionId: session.id,
              backendSessionId: session.backendSessionId, continuity: details.continuity, reconnecting: false });
            applyLocalRecovery(workspaceId, { type: "SESSION_CONFIRMED_ABSENT", sessionId: session.id,
              backendSessionId: session.backendSessionId!, key: admissionKey, token: admissionToken });
            return getWorkspaceSnapshot(workspaceId)?.sessions[session.id]?.lifecycle === "exited"
              ? { kind: "exited" } : { kind: "cancelled" };
          }
          if (session.incarnation && details.incarnation && session.incarnation !== details.incarnation) return { kind: "blocked", reason: "identity_conflict" };
          const authority = details.recoveryAuthority;
          if (authority?.status === "blocked" || authority?.status === "identity_conflict" || authority?.status === "correction_required") return { kind: "blocked", reason: "identity_conflict", error: authority };
          const resolvedDaemonEpoch = details.daemonEpoch ?? authority?.daemonEpoch;
          if (!session.incarnation || details.incarnation !== session.incarnation || !resolvedDaemonEpoch) return { kind: "retryable", reason: "owner_unknown" };
          if (authority?.status === "affirmative_exit" && authority.incarnation === session.incarnation &&
              authority.daemonEpoch === session.daemonEpoch) {
            applyLocalRecovery(workspaceId, { type: "SESSION_AFFIRMATIVE_EXIT", sessionId: session.id,
              backendSessionId: session.backendSessionId!, incarnation: session.incarnation, daemonEpoch: session.daemonEpoch,
              key: admissionKey, token: admissionToken, exitCode: authority.exitCode, exitReason: authority.processExitReason });
            return getWorkspaceSnapshot(workspaceId)?.sessions[session.id]?.lifecycle === "exited"
              ? { kind: "exited", exitCode: authority.exitCode } : { kind: "cancelled" };
          }
          if (!details.running || authority?.status !== "running" || authority.incarnation !== session.incarnation ||
              authority.daemonEpoch !== resolvedDaemonEpoch) return { kind: "retryable", reason: "owner_unknown" };
          const snapshot = getWorkspaceSnapshot(workspaceId)!;
          const action: WorkspaceAction = { type: "REBIND_SESSION_BACKEND", sessionId: session.id,
            backendSessionId: session.backendSessionId!, daemonEpoch: resolvedDaemonEpoch,
            incarnation: session.incarnation, recoveryKey: formatRecoveryKey(identity), recoveryToken: attempt.token };
          const hydrateAction: WorkspaceAction | null =
            details.running && details.agentReleased === true
              ? {
                  type: "APPLY_PROVIDER_SESSION",
                  sessionId: session.id,
                  providerSession: null,
                  agentType: null,
                  authoritative: true,
                }
              : (details.providerSession || details.agentType)
                ? {
                    type: "APPLY_PROVIDER_SESSION",
                    sessionId: session.id,
                    providerSession: details.providerSession ?? null,
                    ...(details.agentType ? { agentType: details.agentType } : {}),
                    authoritative: true,
                  }
                : null;
          const afterRebind = workspaceReducer(snapshot, action);
          const next = hydrateAction ? workspaceReducer(afterRebind, hydrateAction) : afterRebind;
          if (!fresh() || !persistLocalRecovery) return { kind: "cancelled" };
          await persistLocalRecovery(workspaceId, next, fresh);
          if (!fresh()) return { kind: "cancelled" };
          owner.admitting = true;
          try {
            applyLocalRecovery(workspaceId, action);
            if (hydrateAction) applyLocalRecovery(workspaceId, hydrateAction);
          }
          finally { owner.admitting = false; }
          const admitted = getWorkspaceSnapshot(workspaceId)?.sessions[session.id];
          if (admitted?.backendSessionId !== session.backendSessionId || admitted.incarnation !== session.incarnation ||
              admitted.lifecycle === "exited" || admitted.daemonEpoch !== resolvedDaemonEpoch || admitted.recoveryToken !== admissionToken ||
              admitted.recoveryKey !== admissionKey || admitted.remoteConnectionState === "reconnecting") return { kind: "cancelled" };
          owner.captured = admitted;
          return { kind: "ready" };
        }, onOutcomeChange: (outcome) => {
          if (outcome.phase === "ready") {
            const current = getWorkspaceSnapshot(workspaceId)?.sessions[session.id];
            if (!matchesLocalRecoveryReceipt(current, owner.captured)) {
              localRecoveryOwners.delete(key);
              for (const requester of [...owner.requesters]) requester({ kind: "cancelled" });
              return;
            }
            let receipts = localRecoveryReceipts.get(workspaceId);
            if (!receipts) { receipts = new Map(); localRecoveryReceipts.set(workspaceId, receipts); }
            receipts.set(session.id, owner.captured);
            localRecoveryOwners.delete(key);
            for (const requester of [...owner.requesters]) requester({ kind: "ready", session: owner.captured });
            return;
          }
          if (outcome.phase === "exited" || outcome.phase === "cancelled") {
            for (const requester of [...owner.requesters]) requester({ kind: outcome.phase });
            return;
          }
          if (outcome.phase !== "blocked") return;
          const current = getWorkspaceSnapshot(workspaceId)?.sessions[session.id];
          if (current?.recoveryKey !== outcome.identityKey || current.recoveryToken !== outcome.token) return;
          applyLocalRecovery(workspaceId, { type: "SESSION_BACKEND_UNAVAILABLE", sessionId: session.id,
            backendSessionId: session.backendSessionId!, attemptKey: outcome.identityKey, attemptToken: outcome.token,
            outcome: "blocked", reason: outcome.reason });
          for (const requester of [...owner.requesters]) requester({ kind: "blocked", reason: "identity_conflict" });
        } });
        localRecoveryOwners.set(key, owner);
        join?.(owner);
        owner.scheduler.start();
      }
    }
  } finally { reconcilingLocalRecovery = false; }
}

const unsubscribeLocalRecoverySnapshots = subscribeWorkspaceSnapshots(() => reconcileLoadedLocalRecovery());

const LOCAL_ABSENCE_CONFIRMATIONS = 2;

/**
 * The daemon's describe answered that it owns no such session after checking its registry and
 * every legacy route. Transport failures, timeouts and an unreachable predecessor
 * (`owner_unavailable`) stay retryable uncertainty (INV-1).
 */
function isConfirmedLocalAbsence(error: unknown): boolean {
  const ipc = toIpcError(error);
  return ipc.code === "SESSION_NOT_FOUND" && ipc.details?.source === "daemon_describe" &&
    ipc.details?.kind === "session_not_found";
}
if (import.meta.hot) import.meta.hot.dispose(() => {
  unsubscribeLocalRecoverySnapshots();
  resetLocalRecoveryForTests();
});
/** Lower bound between two fallback session-id probes for the same pane and agent. */
const PROVIDER_SESSION_PROBE_INTERVAL_MS = 2_000;

/** Manifest ids whose provider session the daemon can discover from the pane's process tree. */
export const PROVIDER_SESSION_PROBE_AGENTS: readonly string[] = [
  "claude", "codex", "copilot", "cursor", "cursor-agent", "kimi", "omo", "gjc", "antigravity",
  "opencode", "omp", "grok", "droid", "cline", "crush", "maho",
];

/**
 * Provider sessions arrive as freshly materialized IPC payloads, so reference equality is
 * meaningless: compare by value or every agent heartbeat churns the session map.
 */
function sameProviderSession(
  a: AgentProviderSession | null | undefined,
  b: AgentProviderSession | null | undefined,
): boolean {
  if (!a || !b) return !a && !b;
  return a.key === b.key && a.id === b.id && (a.transcriptPath ?? null) === (b.transcriptPath ?? null)
    && a.launcher === b.launcher;
}

/**
 * How long after arming an auto-resume attention suppression that suppression stays
 * effective. The resume blip (agent re-landing at its prompt) arrives within seconds of
 * the reconnect; a genuine first completion needs the user to notice, orient, and prompt,
 * so anything later must notify instead of being eaten.
 */
export const ATTENTION_SUPPRESSION_WINDOW_MS = 120_000;

export { LANE_LIFECYCLE_UNDO_MS, type LaneLifecycleAction };

/** The state a pending action will land the row in, for the optimistic sidebar overlay. */
export function pendingLaneLifecycleState(pending: PendingLaneLifecycle): LaneLifecycleState | null {
  switch (pending.action) {
    case "pin": return "pinned";
    case "settle": return "settled";
    case "snooze": return "snoozed";
    case "archive": return "archived";
    case "activate": return "active";
    default: return null;
  }
}

/**
 * The owners rows are rendered, looked up and written under: the known owners once the holder
 * answered with key format 2, otherwise none, which keeps every key and section id legacy.
 */
export function renderedLaneOwners(state: Pick<WorkspaceState, "laneKeyFormat" | "laneOwners">): Record<string, LaneOwner> | undefined {
  return state.laneKeyFormat === QUALIFIED_LANE_KEY_FORMAT ? state.laneOwners : undefined;
}

/**
 * The lane holder predates key format 2: a listing that carried this machine's owners was answered
 * without `keyFormat: 2`, so rows stay under viewer-relative legacy keys.
 */
export function laneHolderTooOld(state: Pick<WorkspaceState, "laneKeyFormat" | "laneOwners">): boolean {
  return state.laneOwners !== undefined && state.laneKeyFormat !== QUALIFIED_LANE_KEY_FORMAT;
}

function renderedLaneOwnerOf(state: Pick<WorkspaceState, "laneKeyFormat" | "laneOwners">): LaneOwnerOf | undefined {
  return laneOwnerLookup(renderedLaneOwners(state));
}

/** How long a lane listing waits for this machine's id before it lists legacy keys; a late id relists. */
export const SELF_MACHINE_ID_WAIT_MS = 5_000;

/**
 * While no lane holder answers, how often the listing is sent again. Nothing announces a holder
 * coming back (a `panel.lanes` frame is published only on a write), so the retry is what clears the
 * sidebar's not-synced line.
 */
export const LANE_HOLDER_RETRY_MS = 30_000;
/** The Web Lock whose holder window runs the lane holder retry. */
export const LANE_HOLDER_RETRY_LOCK = "ferryx.lanes.holder-retry";
/** How long a lane listing may go unanswered before it is given up and the next one can go out. */
export const LANE_LISTING_TIMEOUT_MS = 10_000;

/**
 * What `refreshLaneLifecycles` lists: every row the sidebar renders - the active project's
 * worktrees, every other project's cached listing and each paired project's root row, which
 * renders before its host lists anything - so the hub converges the legacy state of all of them.
 * A row whose machine is known carries the canonical key plus its legacy key and section whatever
 * the holder's key format: an older hub ignores the extra fields and finds nothing under the
 * canonical key, and an upgraded one copies the legacy state on this very call.
 */
function renderedLaneIdentities(
  state: Pick<WorkspaceState, "workspaceId" | "worktrees" | "laneOwners">,
  projects: readonly RegisteredProject[],
  inactiveProjectWorktrees: Readonly<Record<string, readonly Worktree[]>>,
): ListedLaneIdentity[] {
  const ownerOf = laneOwnerLookup(state.laneOwners);
  const listed = new Map<string, ListedLaneIdentity>();
  const add = (row: Worktree, workspaceId: string | undefined) => {
    const identity = listedLaneIdentity(row, workspaceId, ownerOf);
    if (!listed.has(identity.worktreeKey)) listed.set(identity.worktreeKey, identity);
  };
  for (const row of state.worktrees) add(row, state.workspaceId);
  for (const project of projects) {
    if (project.workspaceId === state.workspaceId) continue;
    for (const row of inactiveProjectWorktrees[project.workspaceId] ?? []) add(row, project.workspaceId);
    if (project.target?.kind === "pairedDaemon") add(projectRootWorktree(project), project.workspaceId);
  }
  return [...listed.values()];
}

/** One change inside its undo window: what it will write, and what the row read before. */
export type PendingLaneLifecycle = {
  worktreeKey: string;
  workspaceId: string;
  path: string;
  action: LaneLifecycleAction;
  until?: string | null;
  /**
   * The row's state before this change. While the row still has it, the write carries the row's
   * newest revision. A cancel keeps the newer server frame instead of restoring this.
   */
  previous: LaneLifecycleState | null;
  /** The revision the write carries once the row's state changed, so the server refuses it. */
  previousRevision: number;
  /** Epoch ms when the window closes and the server write happens. */
  expiresAt: number;
};

type WorkspaceTerminalActivity = TerminalActivity;

export type WorkspaceState = {
  workspaceId?: string;
  worktrees: Worktree[];
  activeWorktreePath: string | null;
  sessions: Record<string, TerminalSession>;
  layout: LayoutState;
  worktreeLayouts?: Record<string, LayoutState>;
  /**
   * The server's lifecycle state per worktree key (`w:<wsId>/<slug>` or `p:<ws>/<path>`). Filled
   * from the server read, so a pin/settle/snooze/archive outlives this window and an app restart.
   * A key absent here has no lifecycle yet and reads `active`.
   */
  laneLifecycle?: Record<string, LaneLifecycleState>;
  laneRevisions?: Record<string, number>;
  /** Revisions of archived rows from `model.archived` (tracked separately so archived rows neither freeze live section order nor lose their expectedRevision on Reactivate). */
  laneArchivedRevisions?: Record<string, number>;
  /** Aggregate model revision from `LaneLifecycleModel.revision`, used to guard complete snapshots against out-of-order regression. */
  laneModelRevision?: number;
  /** Read-only PR observations from the same lifecycle response, keyed by worktree key. */
  lanePullRequests?: Record<string, LanePullRequestView | null>;
  /** The per-worktree pin set folded from `SET_TAB_PINNED`, keyed like `laneLifecycle`. */
  lanePinnedTabs?: Record<string, string[]>;
  /** The server-owned section order (`workspaceId -> lifecycle keys`) the sidebar renders by. */
  laneOrder?: Record<string, string[]>;
  /** App-global durable outbox of pending/retrying/rejected worktree reorder writes, keyed by groupId. */
  laneOrderOutbox?: WorktreeOrderOutboxMap;
  /** App-global local fallback worktree order (before one-time server import or when hub IPC is absent). */
  localWorktreeOrder?: WorktreeOrder;
  /**
   * The holder's lane key format: 2 once a lane answer or `panel.lanes` frame carried
   * `keyFormat: 2`. Rows are rendered, looked up and written under machine-qualified keys and
   * group section ids only then; absent (no answer yet, or an older holder) keeps the legacy keys.
   * It never goes back within a session: a later answer without the field leaves it at 2.
   */
  laneKeyFormat?: number;
  /** Each registered project's lane owner by its workspace id (`laneOwnersOf`); absent until one is known. */
  laneOwners?: Record<string, LaneOwner>;
  /**
   * The last lane listing found no reachable holder (`SUPERVISOR_STANDBY`, or `SUPERVISOR_UNAVAILABLE`
   * while signed in), so the sidebar keeps its local order and says it is not synced. Cleared by the
   * next lane answer or `panel.lanes` frame, and when there is no lane transport.
   */
  laneHolderUnreachable?: boolean;
  /** Changes still inside their undo window. A cancelled entry is removed with no write. */
  lanePending?: Record<string, PendingLaneLifecycle>;
  /** Optional for backwards compatibility with persisted/test states created before activity tracking. */
  activityBySessionId?: Record<string, TerminalActivity>;
  attentionEpisodeAtBySession?: Record<string, number>;
  /**
   * Sessions whose NEXT attention transition is app-initiated noise (e.g. auto-resume
   * landing at a prompt). Values are the epoch-ms timestamp when suppression was armed;
   * legacy `true` reads as freshly armed. A resume blip lands within seconds, while a
   * genuine first completion needs a user round-trip — so only attention inside
   * `ATTENTION_SUPPRESSION_WINDOW_MS` of the arm is suppressed, and anything later
   * notifies (and still consumes the flag).
   */
  attentionSuppressions?: Record<string, number | boolean>;
};

export type WorkspaceServices = {
  ensureTerminalEvents: () => Promise<void>;
  spawnTerminal: (request: {
    workspaceId: string;
    worktree: WorktreeIdentity | null;
    cwd?: string | null;
    clientRequestId?: string | null;
    shell?: string | null;
    inheritFromSessionId?: string | null;
    startup?: SpawnTerminalRequest["startup"];
    cols?: number | null;
    rows?: number | null;
  }) => Promise<string>;
  /** Optional detailed spawn carrying the daemon-resolved cwd and the session identity; enables
   *  the single-hop split path and lets a spawned pane record its incarnation immediately. */
  spawnTerminalDetailed?: (request: {
    workspaceId: string;
    worktree: WorktreeIdentity | null;
    cwd?: string | null;
    clientRequestId?: string | null;
    shell?: string | null;
    inheritFromSessionId?: string | null;
    startup?: SpawnTerminalRequest["startup"];
    cols?: number | null;
    rows?: number | null;
  }) => Promise<{ sessionId: string; daemonEpoch?: string | null; session?: { cwd?: string | null; incarnation?: string | null } | null }>;
  /** Optional batch spawn for restore/recovery; falls back to per-session spawns when absent. */
  spawnTerminalsBatch?: (spawns: Array<Parameters<WorkspaceServices["spawnTerminal"]>[0]>) => Promise<Array<{ index: number; sessionId: string | null; error: string | null }>>;
  getTerminalCwd: (sessionId: string) => Promise<string | null>;
  /** Optional daemon inventory; lets a click re-attach a session that already runs in a worktree
   *  and lets a worktree refresh keep sessions whose worktree is gone. Absent means "unknown". */
  listTerminalSessions?: () => Promise<TerminalSessionSummary[]>;
  /** The same rows with their completeness, for what is decided from a missing one. */
  listTerminalInventory?: () => Promise<TerminalSessionList>;
  /** Reads the layout the desktops of an SSH or paired project share; absent, a worktree opens a shell unasked. */
  readSharedLayout?: typeof readSharedLayout;
  closeTerminal: (sessionId: string, options?: { removePanes?: boolean }) => Promise<void>;
  waitForTerminalExit: (sessionId: string, timeoutMs: number) => Promise<void>;
  writeTerminal?: (request: { sessionId: string; data: string }) => Promise<void>;
  splitOperation?: (request: import("../lib/types").SplitOperationRequest) => Promise<import("../lib/types").SplitOperationResponse>;
  splitCreate?: typeof tauriIpc.spawnTerminalDetailed;
  splitAttach?: typeof tauriIpc.attachTerminal;
  /** Measures the initial PTY grid for a pane about to be spawned; null when geometry is unavailable. */
  measureInitialGeometry?: (target: InitialGeometryTarget) => Promise<InitialPtyGrid | null>;
  /** This machine's account machine id, which keys local rows; defaults to `accountProjectIdentity.selfMachineId`. */
  selfMachineId?: () => Promise<string | null>;
  /**
   * Web Locks for the lane holder retry; `navigator.locks` by default. Null runs the retry in the
   * primary window only.
   */
  locks?: Pick<LockManager, "request"> | null;
};

export type SplitPaneOptions = {
  position?: "first" | "second";
  view?: PaneView;
  agentType?: string;
  content?: PaneContent;
  /** Host-validated startup for the new pane. A continuation does not mutate the source pane. */
  startup?: SpawnTerminalRequest["startup"];
};

export type OpenTabOptions = {
  cwd?: string | null;
  /** Backend session whose live directory the tab opens in; `cwd` is its last known one. `null` when
   * that session has ended. Set either way, a directory outside the worktree opens the root instead. */
  inheritFromSessionId?: string | null;
  /** User-set tab name carried over from a duplicated tab. */
  customLabel?: string;
  startup?: SpawnTerminalRequest["startup"];
  agentType?: string;
  fallbackCommand?: string;
};

export type TabSplitEdge = "left" | "right" | "top" | "bottom";

/** A backend session spawned by the caller before opening its tab. The daemon epoch and
 *  incarnation are required for the pane's durable attach tuple, so callers must pass the
 *  identity reported by the detailed spawn rather than a bare session id. */
/** The setup step of a just-created worktree: the command, and the startup that runs it. */
export type WorktreeSetupSpawn = {
  command: string;
  /** `null` when the daemon refused the startup kind and the command is typed instead. */
  startup: SpawnTerminalRequest["startup"];
};

export type NewWorktreeTab = {
  tabId: string | null;
  /** Backend session of the tab spawned for this call; null when an existing tab was reused. */
  createdBackendSessionId: string | null;
  typeSetupCommand: boolean;
};

export type PreSpawnedBackend = {
  sessionId: string;
  agentType?: string;
  daemonEpoch: string | null;
  incarnation: string | null;
  /** Attach generation the session last had in another window. The new pane attaches with a
   *  strictly higher one, because the backend rejects an attach older than its resident binding. */
  attemptGeneration?: number;
};

export {
  clearHmrWorkspaceState,
  getHmrWorkspaceState,
  setHmrWorkspaceState,
  type HmrWorkspaceStoreData,
} from "./hmrWorkspaceState";

import { getHmrWorkspaceState, setHmrWorkspaceState } from "./hmrWorkspaceState";
import { getWorkspaceSnapshot, listWorkspaceSnapshots, setWorkspaceSnapshot, subscribeWorkspaceSnapshots } from "./workspaceSnapshotCache";
import { createWorkspaceStateStore, useExternalSelector, type WorkspaceStateStore } from "./workspaceStateStore";
import { getWorkspaceRestoreStatus } from "./workspaceRestore";
import { deletedWorktreeSessions, deletionIds, forgetDeletedSessions, markDeletedSessions } from "./deletedWorktrees";
import { ownerHeldSessions } from "./ownerHeldSessions";

export type WorkspaceAction =
  | { type: "LOCAL_RECOVERY_ATTEMPT"; sessionId: string; key: string; token: number }
  | {
      type: "SET_WORKTREES";
      worktrees: Worktree[];
      /** Rows the listing left out whose worktrees still hold a retained session. */
      held?: readonly Worktree[];
      /** Backend sessions the daemon still runs; their sessions and tabs survive even when the
       *  worktree they point at is no longer listed (a removed worktree keeps its PTY alive). */
      retainedSessionIds?: readonly string[];
    }
  /** Adds rows, or replaces those with the same path; it never removes a worktree, tab or session. */
  | { type: "ADD_WORKTREES"; worktrees: readonly Worktree[] }
  | { type: "RESTORE_WORKSPACE"; state: WorkspaceState }
  | { type: "SELECT_WORKTREE"; path: string }
  | { type: "ADD_TAB_WITH_SESSION"; tab: WorkspaceTab; session?: TerminalSession; targetWorktreePath?: string; activate?: boolean; view?: PaneView; leafId?: string }
  | {
      type: "CLOSE_TAB";
      tabId: string;
      replacement?: { tab: WorkspaceTab; session?: TerminalSession };
    }
  /** The user closed a session: every pane showing it goes, in every parked layout. */
  | { type: "SESSION_CLOSED"; sessionId: string | null; backendSessionId: string | null }
  | { type: "UPDATE_BROWSER_TAB"; tabId: string; browserId?: string; updates: Partial<BrowserTab> }
  | { type: "ACTIVATE_TAB"; tabId: string }
  | { type: "UPDATE_FILE_TAB"; tabId: string; line: number | null; col: number | null; path?: string; remote?: FilePreviewOpenRequest["remote"] }
  | { type: "REORDER_TAB"; tabId: string; targetIndex: number }
  | { type: "RENAME_TAB"; tabId: string; label: string }
  | { type: "SET_REMOTE_BROWSER_TITLE"; hostId: string; browserId: string; title: string }
  | { type: "SET_TAB_PINNED"; tabId: string; pinned: boolean }
  | {
      type: "SET_LANE_LIFECYCLE_MODEL";
      rows: Record<string, LaneLifecycleState>;
      pinnedTabs: Record<string, string[]>;
      order: Record<string, string[]>;
      pullRequests?: Record<string, LanePullRequestView | null>;
      revisions?: Record<string, number>;
      archivedRevisions?: Record<string, number>;
      hasArchivedList?: boolean;
      modelRevision?: number;
      completeSnapshot?: boolean;
      fromReconcile?: boolean;
      projectedSectionsByGroup?: Record<string, string>;
      frameRevisions?: Record<string, number>;
      keyFormat?: number;
      clearRejectedSections?: boolean;
    }
  | { type: "SET_WORKTREE_ORDER_OUTBOX"; outbox: WorktreeOrderOutboxMap }
  | { type: "SET_LOCAL_WORKTREE_ORDER"; order: WorktreeOrder }
  | { type: "SET_LANE_OWNERS"; owners: Record<string, LaneOwner> | undefined }
  | { type: "SET_LANE_HOLDER_UNREACHABLE"; unreachable: boolean }
  | { type: "BEGIN_LANE_LIFECYCLE"; pending: PendingLaneLifecycle }
  | { type: "CANCEL_LANE_LIFECYCLE"; worktreeKey: string }
  | { type: "COMMIT_LANE_LIFECYCLE"; worktreeKey: string; state: LaneLifecycleState; revision: number, pinnedTabs?: string[]; pullRequest?: LanePullRequestView | null }
  | {
      type: "SPLIT_PANE";
      tabId: string;
      targetLeafId?: string;
      direction: PaneDirection;
      position?: "first" | "second";
      newLeafId: string;
      content?: PaneContent;
      view?: PaneView;
      /**
       * Required for a terminal leaf; omitted by a content-driven split (browser, remote desktop),
       * which has no session to clone and must not register one.
       */
      session?: TerminalSession;
    }
  | { type: "MOVE_TAB_TO_GROUP"; sourceTabId: string; targetGroupId: string; targetIndex?: number }
  | {
      type: "MOVE_TAB_TO_SPLIT";
      sourceTabId: string;
      targetGroupId: string;
      direction: PaneDirection;
      position?: "first" | "second";
      /** Pre-minted by `dispatch` so both of its reductions name the new tab group identically. */
      newGroupId?: string;
    }
  | {
      type: "MOVE_TAB_TO_PANE_SPLIT";
      sourceTabId: string;
      targetTabId: string;
      targetLeafId: string;
      direction: PaneDirection;
      position?: "first" | "second";
      /** Pre-minted by `dispatch` so both of its reductions rename colliding leaves identically. */
      movedLeafId?: string;
    }
  | {
      type: "DETACH_PANE_TO_TAB";
      sourceTabId: string;
      leafId: string;
      newTab: WorkspaceTab;
      targetGroupId?: string;
      targetIndex?: number;
    }
  | {
      type: "CLOSE_PANE";
      tabId: string;
      leafId: string;
    }
  /** The host ended this browser session: drop every pane and tab that shows it, in any layout. */
  | { type: "BROWSER_SESSION_GONE"; browserId: string }
  | { type: "FOCUS_PANE"; tabId: string; leafId: string }
  | { type: "SET_PANE_VIEW"; tabId: string; leafId: string; view: PaneView }
  | { type: "SET_SESSION_EXECUTION_MODE"; sessionId: string; executionMode: PaneExecutionMode }
  | {
      type: "SET_PANE_RATIO";
      tabId: string;
      path: string;
      ratio: number;
      isolated?: boolean;
      seam?: ResolvedSeam | null;
    }
  | { type: "SET_TAB_GROUP_RATIO"; path: string; ratio: number }
  | { type: "EQUALIZE_TAB_GROUP_RUN"; path: string }
  | { type: "EQUALIZE_PANE_RUN"; tabId: string; path: string }
  | { type: "SWAP_PANES"; tabId: string; sourceLeafId: string; targetLeafId: string }
  | { type: "TOGGLE_PANE_EXPANDED"; tabId: string; leafId: string }
  | { type: "SESSION_LIFECYCLE"; backendSessionId: string; lifecycle: TerminalLifecycle; incarnation?: string | null; daemonEpoch?: string | null; exitCode?: number | null; exitReason?: ExitReason | null }
  | {
      type: "SESSION_BACKEND_UNAVAILABLE";
      sessionId: string;
      backendSessionId: string | null;
      spawnFailed?: boolean;
      bindingKey?: string | null;
      attemptKey?: string | null;
      attemptToken?: string | number | null;
      recoveryKey?: string | null;
      recoveryToken?: number | null;
      outcome?: "retryable" | "blocked";
      recoveryState?: SessionRecoveryState;
      reason: string;
    }
  | {
      type: "SESSION_AFFIRMATIVE_EXIT";
      sessionId: string;
      backendSessionId: string;
      incarnation?: string | null;
      daemonEpoch?: string | null;
      token?: number | null;
      key?: string | null;
      exitCode?: number | null;
      exitReason?: ExitReason | null;
      reason?: string | null;
    }
  | { type: "SESSION_CONFIRMED_ABSENT"; sessionId: string; backendSessionId: string; key: string; token: number }
  | { type: "LOCAL_SPLIT_UPDATE"; session: LocalSplitSession }
  | { type: "LOCAL_SPLIT_REMOVE"; sessionId: string }
  | {
      type: "LOCAL_SESSIONS_RECONCILED";
      live: import("./workspaceRestore").LocalLiveSessionMap | null;
    }
  | { type: "SESSION_REMOTE_STATUS"; status: import("../lib/types").SshRecoveryStatus; daemonEpoch?: string | null }
  /** SSH auto recovery slowed down to capped background retries after `SSH_AUTO_RETRY_LIMIT` attempts, or resumed. */
  | { type: "SESSION_REMOTE_RECOVERY_PAUSED"; backendSessionId: string; paused: boolean }
  /** What became of the last session of an SSH pane that was restored without a running one. */
  | { type: "LAST_SESSION_ANSWERED"; sessionId: string; lastBackendSessionId: string; answer: Exclude<LastSessionAnswer["kind"], "running"> }
  /** The owning daemon confirmed this exact remote backend gone (paired affirmative exit/expiry). */
  | { type: "REMOTE_SESSION_GONE"; sessionId: string; backendSessionId: string; endRecorded?: boolean }
  | {
      /** What the owner reported about a pane that is not lost, or why it has no process. */
      type: "PANE_CONTINUITY";
      sessionId: string;
      backendSessionId: string | null;
      continuity: import("../lib/types").PaneContinuity | null;
      /** The paired owner's session the pane belongs to; absent for a local pane. */
      owner?: import("../lib/types").OwnerSessionRef;
      reconnecting: boolean;
      /** The owner keeps the pane but has no process for it. */
      ended?: boolean;
    }
  | { type: "REMOTE_SESSION_EXITED"; sessionId: string; backendSessionId: string }
  | {
      type: "SET_RECONNECT_LIFECYCLE";
      sessionId: string;
      lifecycle: ReconnectLifecycle;
      error?: StructuredIpcError | null;
      requestId?: string | null;
    }
  | { type: "APPLY_PROVIDER_SESSION"; sessionId: string; providerSession: AgentProviderSession | null; agentType?: string | null; authoritative?: boolean }
  | {
      type: "REBIND_SESSION_BACKEND";
      /** Set when a paired pane follows its owner to another session. */
      ownerSessionId?: string;
      continuity?: import("../lib/types").PaneContinuity | null;
      agentType?: string;
      providerSession?: import("../lib/types").AgentProviderSession;
      sessionId: string;
      backendSessionId: string;
      cwd?: string;
      daemonEpoch?: string | null;
      incarnation?: string | null;
      clearAgent?: boolean;
      pendingAttachment?: boolean;
      recoveryKey?: string | null;
      recoveryToken?: number | null;
    }
  | { type: "SESSION_TITLE_ACTIVITY"; tabId: string; sessionId: string; title: string; observed?: boolean }
  | {
      type: "SESSION_SCREEN_ACTIVITY";
      tabId: string;
      sessionId: string;
      state: "working" | "blocked" | "idle";
      ruleId: string;
      manifestId?: string;
      /// The resolved agent identity carried by the same report. Identity alone can be the whole
      /// news (an `omo` pane correcting to `maho` at an unchanged idle), so it rides beside the
      /// activity rather than being folded into it.
      agentType?: string;
      providerSession?: AgentProviderSession | null;
      detail?: string | null;
      isSnapshot?: boolean;
      outcome?: AgentOutcome | null;
      kind?: AgentBlockedKind | null;
      observed?: boolean;
      /// `agentType` is the daemon's settled identity for the pane; only such a report may replace
      /// an identity the pane already holds.
      authoritativeIdentity?: boolean;
      /// `launchArgv`: `providerSession` is only what the agent was started with, so it may fill
      /// an empty conversation but not replace a stored one.
      stateSource?: AgentStateSource | null;
    }
  | { type: "RESET_AGENT_STATE"; sessionId: string }
  | { type: "MARK_SESSION_ACTIVITY_SEEN"; sessionId: string }
  | { type: "SUPPRESS_NEXT_ATTENTION"; sessionId: string }
  | { type: "FOCUS_EXISTING_SESSION"; sessionId: string };

type UseWorkspaceStoreOptions = {
  workspaceId?: string;
  initialWorktrees?: Worktree[];
  services?: WorkspaceServices;
  registeredProjects?: readonly RegisteredProject[];
  inactiveProjectWorktrees?: Readonly<Record<string, readonly Worktree[]>>;
  /**
   * What the caller re-renders on. "all" (the default) renders on every change and returns the
   * activity views. "structure" renders only when the workspace's structure changes; the caller
   * reads volatile data through `useWorkspaceActivity(store.activity, selector)` in the components
   * that draw it, so a title or agent-state report never re-renders the caller.
   */
  subscription?: "all" | "structure";
};

const EMPTY_REGISTERED_PROJECTS: readonly RegisteredProject[] = [];
const EMPTY_INACTIVE_WORKTREES: Readonly<Record<string, readonly Worktree[]>> = {};

// Optional tauri IPC additions (M8/M9) resolved lazily so test doubles that mock
// "../lib/tauri" without them keep working; production always has both.
function optionalTauriFn(name: "spawnTerminalDetailed" | "spawnTerminalsBatch" | "listTerminalSessions" | "listTerminalInventory" | "layoutGetCurrent" | "onSupervisorPanelEvent" | "onLocalPanesChanged"): unknown {
  try {
    return (tauriIpc as Record<string, unknown>)[name];
  } catch {
    return undefined;
  }
}

const defaultServices: WorkspaceServices = {
  ensureTerminalEvents,
  spawnTerminal,
  get spawnTerminalDetailed() {
    return optionalTauriFn("spawnTerminalDetailed") as WorkspaceServices["spawnTerminalDetailed"];
  },
  get spawnTerminalsBatch() {
    return optionalTauriFn("spawnTerminalsBatch") as WorkspaceServices["spawnTerminalsBatch"];
  },
  getTerminalCwd,
  get listTerminalSessions() {
    return optionalTauriFn("listTerminalSessions") as WorkspaceServices["listTerminalSessions"];
  },
  get listTerminalInventory() {
    return optionalTauriFn("listTerminalInventory") as WorkspaceServices["listTerminalInventory"];
  },
  get readSharedLayout() {
    return optionalTauriFn("layoutGetCurrent") ? readSharedLayout : undefined;
  },
  closeTerminal,
  waitForTerminalExit,
  get writeTerminal() {
    return tauriIpc.writeTerminal;
  },
  get splitOperation() {
    return tauriIpc.spawnTerminalSplitOperation;
  },
  get splitCreate() {
    return tauriIpc.spawnTerminalDetailed;
  },
  get splitAttach() {
    return tauriIpc.attachTerminal;
  },
  measureInitialGeometry,
};

type WorkspaceActivityInputs = {
  workspaceId: string;
  registeredProjects: readonly RegisteredProject[];
  inactiveProjectWorktrees: Readonly<Record<string, readonly Worktree[]>>;
};

type WorktreeActivityViews = ReturnType<typeof mergeUnmountedDaemonWorktreeActivities>;

/** Everything a title, activity or agent-state report changes, derived once per change. */
export type WorkspaceActivityViews = {
  /** The mounted workspace's live state, volatile fields included. */
  state: WorkspaceState;
  /** The parked workspaces' snapshots; the mounted workspace's own entry may be among them. */
  parkedSnapshots: ReadonlyArray<readonly [string, WorkspaceState]>;
  sessionStatus: SessionStatusSnapshot;
  attentionBySessionId: AttentionBySessionId;
  agents: ActiveAgent[];
  tabActivity: ReturnType<typeof selectTabActivitySummaries>;
  worktreeActivity: WorktreeActivityViews["worktreeActivity"];
  worktreeActivityByKey: WorktreeActivityViews["worktreeActivityByKey"];
  paneActivityBySessionId: Record<string, TerminalActivity> | undefined;
};

/**
 * The volatile slice of one `useWorkspaceStore` instance: its live state, the parked snapshots and
 * the daemon's session status, with the views derived from them. Views are recomputed lazily and
 * keep their identity while their inputs do, so every subscriber shares one derivation.
 */
export type WorkspaceActivitySource = {
  getState: () => WorkspaceState;
  getViews: () => WorkspaceActivityViews;
  subscribe: (listener: () => void) => () => void;
  /** Takes the hook's props during render; `publishInputs` announces them once committed. */
  setInputs: (inputs: WorkspaceActivityInputs) => void;
  publishInputs: () => void;
};

function createMemo<R>(): (deps: readonly unknown[], compute: () => R) => R {
  let last: { deps: readonly unknown[]; value: R } | null = null;
  return (deps, compute) => {
    const previous = last;
    if (previous && previous.deps.length === deps.length && deps.every((dep, index) => Object.is(dep, previous.deps[index]))) {
      return previous.value;
    }
    const value = compute();
    last = { deps, value };
    return value;
  };
}

type ParkedWorkspaceSummaryCacheEntry = {
  readonly ownerId: string;
  readonly attention: AttentionBySessionId;
  readonly attentionSnapshot: AttentionSnapshot;
  readonly ownersVersion: number;
  readonly unscoped: Record<string, ActivitySummary>;
  readonly scoped: Record<string, ActivitySummary>;
};

const parkedWorkspaceSummaryCache = new WeakMap<WorkspaceState, ParkedWorkspaceSummaryCacheEntry>();

type SnapshotBoundKeysCacheEntry = {
  readonly layout: LayoutState;
  readonly worktreeLayouts: WorkspaceState["worktreeLayouts"];
  readonly sessions: WorkspaceState["sessions"];
  readonly hostId: string;
  readonly ownersVersion: number;
  readonly keys: readonly string[];
};

const snapshotBoundKeysCache = new WeakMap<WorkspaceState, SnapshotBoundKeysCacheEntry>();

function getBoundBackendKeysForSnapshot(
  snapshot: WorkspaceState,
  hostId: string,
  ownersVersion: number,
): readonly string[] {
  const cached = snapshotBoundKeysCache.get(snapshot);
  if (
    cached &&
    cached.layout === snapshot.layout &&
    cached.worktreeLayouts === snapshot.worktreeLayouts &&
    cached.sessions === snapshot.sessions &&
    cached.hostId === hostId &&
    cached.ownersVersion === ownersVersion
  ) {
    return cached.keys;
  }
  const keys: string[] = [];
  const tabSessionIdsIndex = getTabSessionIdsIndex(snapshot);
  for (const sessionIds of tabSessionIdsIndex.values()) {
    for (const sessionId of sessionIds) {
      const backendId = snapshot.sessions[sessionId]?.backendSessionId;
      // The daemon reports a paired session by its owner's id; its pane holds a proxy id.
      if (backendId) keys.push(`${hostId}\0${owningBackendSessionId(sessionId, backendId)}`);
    }
  }
  snapshotBoundKeysCache.set(snapshot, {
    layout: snapshot.layout,
    worktreeLayouts: snapshot.worktreeLayouts,
    sessions: snapshot.sessions,
    hostId,
    ownersVersion,
    keys,
  });
  return keys;
}

function getCachedParkedWorkspaceSummaries(
  ownerId: string,
  snapshot: WorkspaceState,
  attention: AttentionBySessionId,
  attentionSnapshot: AttentionSnapshot,
  ownersVersion: number,
  attentionByBackendId: ReadonlyMap<string, AttentionItem>,
): { readonly unscoped: Record<string, ActivitySummary>; readonly scoped: Record<string, ActivitySummary> } {
  const cached = parkedWorkspaceSummaryCache.get(snapshot);
  if (
    cached &&
    cached.ownerId === ownerId &&
    cached.attention === attention &&
    cached.attentionSnapshot === attentionSnapshot &&
    cached.ownersVersion === ownersVersion
  ) {
    return cached;
  }
  const unscoped = selectWorktreeActivitySummaries(snapshot, attention, attentionByBackendId);
  const scopedOwnerId = snapshot.workspaceId ?? ownerId;
  let scoped: Record<string, ActivitySummary>;
  if (!scopedOwnerId) {
    scoped = {};
  } else {
    const byPathForScoped =
      snapshot.workspaceId === scopedOwnerId
        ? unscoped
        : selectWorktreeActivitySummaries({ ...snapshot, workspaceId: scopedOwnerId }, attention, attentionByBackendId);
    scoped = {};
    for (const [path, summary] of Object.entries(byPathForScoped)) {
      scoped[worktreeActivityKey(scopedOwnerId, path)] = summary;
    }
  }
  const entry: ParkedWorkspaceSummaryCacheEntry = {
    ownerId,
    attention,
    attentionSnapshot,
    ownersVersion,
    unscoped,
    scoped,
  };
  parkedWorkspaceSummaryCache.set(snapshot, entry);
  return entry;
}

export function attentionBySessionIdFor(
  sessionStatus: SessionStatusSnapshot,
  registeredProjects: readonly RegisteredProject[],
): AttentionBySessionId {
  const entries: Record<string, SessionAttention> = {};
  const byHost = new Map<string, Array<readonly [string, SessionAttention]>>();
  // Keep backend-id entries for callers, but all workspace selectors use scoped entries.
  // The store's rows are already derived; their group is not judged again here.
  for (const session of sessionStatus.sessions) {
    const entry = sessionAttentionOf(session);
    if (!entry) continue;
    const backendId = backendSessionIdOf(session.sessionRef);
    entries[backendId] = entry;
    entries[`${session.hostId}\0${backendId}`] = entry;
    let hostList = byHost.get(session.hostId);
    if (!hostList) {
      hostList = [];
      byHost.set(session.hostId, hostList);
    }
    hostList.push([backendId, entry]);
  }
  if (byHost.size > 0 && registeredProjects.length > 0) {
    const hostIdMap = getWorkspaceHostIdMap(registeredProjects);
    for (const project of registeredProjects) {
      const hostId = resolveWorkspaceHostId(project.workspaceId, hostIdMap);
      const hostList = byHost.get(hostId);
      if (!hostList) continue;
      for (const [backendId, entry] of hostList) {
        entries[`${project.workspaceId}\0${backendId}`] = entry;
      }
    }
  }
  return entries;
}

/** Plain-data equality for caller-supplied inputs (projects, worktree lists). */
function sameData(a: unknown, b: unknown): boolean {
  return a === b || JSON.stringify(a) === JSON.stringify(b);
}

export function createWorkspaceActivitySource(
  store: Pick<WorkspaceStateStore, "getState" | "subscribe">,
): WorkspaceActivitySource {
  let inputs: WorkspaceActivityInputs = {
    workspaceId: DEFAULT_WORKSPACE_ID,
    registeredProjects: EMPTY_REGISTERED_PROJECTS,
    inactiveProjectWorktrees: EMPTY_INACTIVE_WORKTREES,
  };
  let parked: ReadonlyArray<readonly [string, WorkspaceState]> = [];
  const parkedEntries = () => {
    const next = listWorkspaceSnapshots();
    const same = next.length === parked.length
      && next.every(([id, snapshot], index) => id === parked[index][0] && snapshot === parked[index][1]);
    if (!same) parked = next;
    return parked;
  };
  const attentionMemo = createMemo<AttentionBySessionId>();
  const attentionByBackendMemo = createMemo<Map<string, AttentionItem>>();
  const agentsMemo = createMemo<ActiveAgent[]>();
  const tabActivityMemo = createMemo<WorkspaceActivityViews["tabActivity"]>();
  const parkedDataMemo = createMemo<{
    readonly parkedUnscoped: Record<string, ActivitySummary>;
    readonly parkedScoped: Record<string, ActivitySummary>;
    readonly parkedBoundBackendKeys: ReadonlySet<string>;
  }>();
  const mountedBoundKeysMemo = createMemo<ReadonlySet<string>>();
  const mountedWorktreeMemo = createMemo<{
    readonly mountedSummaries: Record<string, ActivitySummary>;
    readonly scopedSummaries: Record<string, ActivitySummary>;
  }>();
  const worktreeActivityMemo = createMemo<WorktreeActivityViews>();
  const paneActivityMemo = createMemo<WorkspaceActivityViews["paneActivityBySessionId"]>();
  const listeners = new Set<() => void>();
  const notify = () => {
    for (const listener of [...listeners]) listener();
  };
  let views: WorkspaceActivityViews | null = null;
  let viewsKey: readonly unknown[] = [];

  const getViews = (): WorkspaceActivityViews => {
    const state = store.getState();
    const sessionStatus = getSessionStatusSnapshot();
    const parkedSnapshots = parkedEntries();
    const attentionSnapshot = getAttentionSnapshot();
    const ownersVersion = pairedSessionOwnersVersion();
    const key = [state, sessionStatus, parkedSnapshots, inputs, attentionSnapshot, ownersVersion];
    if (views && key.every((entry, index) => Object.is(entry, viewsKey[index]))) return views;
    viewsKey = key;
    const { registeredProjects, inactiveProjectWorktrees } = inputs;
    const workspaceId = inputs.workspaceId;
    const mountedId = state.workspaceId ?? workspaceId;
    const attention = attentionMemo([sessionStatus, registeredProjects], () => attentionBySessionIdFor(sessionStatus, registeredProjects));
    const attentionByBackendId = attentionByBackendMemo(
      [attentionSnapshot, ownersVersion],
      () => selectAttentionByBackendSessionId(attentionSnapshot),
    );
    const parkedData = parkedDataMemo(
      [mountedId, parkedSnapshots, attention, attentionSnapshot, ownersVersion, registeredProjects],
      () => {
        const parkedUnscoped: Record<string, ActivitySummary> = {};
        const parkedScoped: Record<string, ActivitySummary> = {};
        const parkedBoundBackendKeys = new Set<string>();
        const hostIdMap = getWorkspaceHostIdMap(registeredProjects);
        for (const [ownerId, snapshot] of parkedSnapshots) {
          if (ownerId === mountedId) continue;
          const summary = getCachedParkedWorkspaceSummaries(
            ownerId,
            snapshot,
            attention,
            attentionSnapshot,
            ownersVersion,
            attentionByBackendId,
          );
          Object.assign(parkedUnscoped, summary.unscoped);
          Object.assign(parkedScoped, summary.scoped);
          const hostId = resolveWorkspaceHostId(ownerId, hostIdMap);
          for (const boundKey of getBoundBackendKeysForSnapshot(snapshot, hostId, ownersVersion)) {
            parkedBoundBackendKeys.add(boundKey);
          }
        }
        return { parkedUnscoped, parkedScoped, parkedBoundBackendKeys };
      },
    );
    const mountedBoundBackendKeys = mountedBoundKeysMemo(
      [state.layout, state.worktreeLayouts, state.sessions, mountedId, registeredProjects, ownersVersion],
      () => {
        const hostId = resolveWorkspaceHostId(mountedId, getWorkspaceHostIdMap(registeredProjects));
        const keys = new Set<string>();
        const tabSessionIdsIndex = getTabSessionIdsIndex(state);
        for (const sessionIds of tabSessionIdsIndex.values()) {
          for (const sessionId of sessionIds) {
            const backendId = state.sessions[sessionId]?.backendSessionId;
            if (backendId) keys.add(`${hostId}\0${owningBackendSessionId(sessionId, backendId)}`);
          }
        }
        return keys;
      },
    );
    const { mountedSummaries, scopedSummaries } = mountedWorktreeMemo(
      [state.layout, state.worktreeLayouts, state.sessions, state.worktrees, state.activityBySessionId,
        state.workspaceId, mountedId, parkedData, attention, attentionSnapshot, ownersVersion],
      () => {
        const liveUnscoped = selectWorktreeActivitySummaries(state, attention, attentionByBackendId);
        const liveForScoped =
          state.workspaceId === mountedId
            ? liveUnscoped
            : selectWorktreeActivitySummaries({ ...state, workspaceId: mountedId }, attention, attentionByBackendId);
        const mergedUnscoped: Record<string, ActivitySummary> = { ...parkedData.parkedUnscoped, ...liveUnscoped };
        const mergedScoped: Record<string, ActivitySummary> = { ...parkedData.parkedScoped };
        if (mountedId) {
          for (const [path, summary] of Object.entries(liveForScoped)) {
            mergedScoped[worktreeActivityKey(mountedId, path)] = summary;
          }
        }
        return { mountedSummaries: mergedUnscoped, scopedSummaries: mergedScoped };
      },
    );
    const { worktreeActivity, worktreeActivityByKey } = worktreeActivityMemo(
      [mountedSummaries, scopedSummaries, sessionStatus, registeredProjects, inactiveProjectWorktrees,
        parkedData.parkedBoundBackendKeys, mountedBoundBackendKeys, attentionSnapshot, ownersVersion],
      () => mergeUnmountedDaemonWorktreeActivities({
        mountedSummaries,
        scopedSummaries,
        daemonSessions: sessionStatus.sessions,
        registeredProjects,
        inactiveProjectWorktrees,
        boundBackendKeys: parkedData.parkedBoundBackendKeys,
        extraBoundBackendKeys: mountedBoundBackendKeys,
        attentionByBackendId,
      }),
    );
    let previousPaneActivity = views?.paneActivityBySessionId;
    views = {
      state,
      parkedSnapshots,
      sessionStatus,
      attentionBySessionId: attention,
      agents: agentsMemo([state.layout, state.worktreeLayouts, state.sessions, state.worktrees, state.activityBySessionId],
        () => selectAgents(state)),
      tabActivity: tabActivityMemo([state.layout, state.worktreeLayouts, state.sessions, state.activityBySessionId, attention, attentionSnapshot, ownersVersion],
        () => selectTabActivitySummaries(state, attention, attentionByBackendId)),
      worktreeActivity,
      worktreeActivityByKey,
      paneActivityBySessionId: paneActivityMemo([state.sessions, state.activityBySessionId, attention, attentionSnapshot, ownersVersion], () => {
        const next = selectPaneActivityBySessionId(state, attention, previousPaneActivity, attentionByBackendId);
        previousPaneActivity = next;
        return next;
      }),
    };
    return views;
  };

  return {
    getState: store.getState,
    getViews,
    subscribe: (listener) => {
      listeners.add(listener);
      const unsubscribers = [
        store.subscribe(listener),
        subscribeWorkspaceSnapshots(listener),
        subscribeSessionStatusStore(listener),
        subscribeAttentionSnapshot(listener),
        subscribePairedSessionOwners(listener),
      ];
      return () => {
        listeners.delete(listener);
        for (const unsubscribe of unsubscribers) unsubscribe();
      };
    },
    setInputs: (next) => {
      // Callers may pass these as fresh literals each render; only a changed value may change the
      // views, or useSyncExternalStore would see a new snapshot on every render and never settle.
      if (next.workspaceId === inputs.workspaceId && sameData(next.registeredProjects, inputs.registeredProjects)
        && sameData(next.inactiveProjectWorktrees, inputs.inactiveProjectWorktrees)) return;
      inputs = next;
    },
    publishInputs: notify,
  };
}

/**
 * Subscribes a component to one selection of a workspace's volatile slice. It renders only when
 * the selection changes under `isEqual`, so a title report re-renders the tab that shows it and
 * nothing that merely sits beside it.
 */
export function useWorkspaceActivity<T>(
  source: WorkspaceActivitySource,
  selector: (views: WorkspaceActivityViews) => T,
  isEqual?: (a: T, b: T) => boolean,
): T {
  return useExternalSelector(source.subscribe, source.getViews, selector, isEqual);
}

const subscribeNothing = () => () => undefined;
const getNoViews = () => null;

function useWorkspaceStoreCore({
  workspaceId = DEFAULT_WORKSPACE_ID,
  initialWorktrees = [],
  services = defaultServices,
  registeredProjects = EMPTY_REGISTERED_PROJECTS,
  inactiveProjectWorktrees = EMPTY_INACTIVE_WORKTREES,
  subscription = "all",
}: UseWorkspaceStoreOptions) {
  const initialRef = useRef<{ state: WorkspaceState; recoveredFromHmr: boolean } | null>(null);
  if (!initialRef.current) {
    initialRef.current = initWorkspaceState({ workspaceId, initialWorktrees });
  }
  const storeRef = useRef<WorkspaceStateStore | null>(null);
  if (!storeRef.current) {
    storeRef.current = createWorkspaceStateStore(initialRef.current.state);
  }
  const workspaceStateStore = storeRef.current;
  const fullSubscription = subscription === "all";
  const state = useSyncExternalStore(
    workspaceStateStore.subscribe,
    fullSubscription ? workspaceStateStore.getState : workspaceStateStore.getStructure,
  );
  const stateRef = useRef(workspaceStateStore.getState());
  const activitySourceRef = useRef<WorkspaceActivitySource | null>(null);
  if (!activitySourceRef.current) {
    activitySourceRef.current = createWorkspaceActivitySource(workspaceStateStore);
  }
  const activitySource = activitySourceRef.current;
  activitySource.setInputs({ workspaceId, registeredProjects, inactiveProjectWorktrees });
  useLayoutEffect(() => activitySource.publishInputs(), [activitySource, workspaceId, registeredProjects, inactiveProjectWorktrees]);
  // A structure subscriber reads the views through `useWorkspaceActivity` where it draws them.
  const views = useSyncExternalStore<WorkspaceActivityViews | null>(
    fullSubscription ? activitySource.subscribe : subscribeNothing,
    fullSubscription ? activitySource.getViews : getNoViews,
  );
  useEffect(() => { void startSessionStatusStore(); }, []);
  // Dispatch nesting depth: the seen diff below runs once a dispatch has fully published.
  const dispatchDepthRef = useRef(0);
  /**
   * The incoming workspace of a project switch, rendered before the store holds it. It is cached
   * per (outgoing state, workspace) so a repeated or StrictMode render shows the same object, and
   * the switch's layout effect publishes exactly the object that was rendered.
   */
  const swapRef = useRef<{
    outgoing: WorkspaceState;
    workspaceId: string;
    state: WorkspaceState;
    recoveredFromHmr: boolean;
  } | null>(null);
  const spawningSessionIdsRef = useRef(new Set<string>());
  const mountedWorkspaceIdRef = useRef(workspaceId);
  // Provenance belongs to the workspace currently mounted; keeping the first
  // one would make restore pick the wrong HMR-vs-disk path after a switch. It is
  // state (not a ref) so the swap below can set it during render without mutating
  // anything a discarded render could leave behind.
  const [provenance, setProvenance] = useState(() => ({
    workspaceId,
    recoveredFromHmr: initialRef.current!.recoveredFromHmr,
  }));

  let renderedState = state;
  let recoveredFromHmr = provenance.recoveredFromHmr;

  if (state.workspaceId !== workspaceId) {
    let swap = swapRef.current;
    if (!swap || swap.outgoing !== state || swap.workspaceId !== workspaceId) {
      const previousWorkspaceId = state.workspaceId ?? mountedWorkspaceIdRef.current;
      const swapped = initWorkspaceState({ workspaceId, initialWorktrees });
      switchDebug("workspace.store.swap", {
        fromWorkspaceId: previousWorkspaceId,
        toWorkspaceId: workspaceId,
        outgoingTabCount: state.layout.tabs.length,
        outgoingSessionCount: Object.keys(state.sessions).length,
        incomingStateWorkspaceId: swapped.state.workspaceId ?? null,
        incomingActiveWorktreePath: swapped.state.activeWorktreePath,
        incomingWorktreeCount: swapped.state.worktrees.length,
        incomingTabCount: swapped.state.layout.tabs.length,
        incomingSessionCount: Object.keys(swapped.state.sessions).length,
        recoveredFromHmr: swapped.recoveredFromHmr,
      });
      swap = {
        outgoing: state,
        workspaceId,
        state: workspaceReducer(state, { type: "RESTORE_WORKSPACE", state: swapped.state }),
        recoveredFromHmr: swapped.recoveredFromHmr,
      };
      swapRef.current = swap;
    }
    renderedState = swap.state;
    recoveredFromHmr = swap.recoveredFromHmr;
    if (provenance.workspaceId !== workspaceId || provenance.recoveredFromHmr !== swap.recoveredFromHmr) {
      setProvenance({ workspaceId, recoveredFromHmr: swap.recoveredFromHmr });
    }
  }

  // Outside a switch stateRef re-syncs to the store every render. Across a workspace switch the
  // refs, the outgoing snapshot and the store move only once the swapped render commits, so a
  // discarded or StrictMode double render cannot repoint them.
  if (mountedWorkspaceIdRef.current === workspaceId && state.workspaceId === workspaceId) {
    stateRef.current = workspaceStateStore.getState();
  }
  useLayoutEffect(() => {
    const previousWorkspaceId = mountedWorkspaceIdRef.current;
    if (previousWorkspaceId === workspaceId) return;
    const outgoing = stateRef.current;
    setWorkspaceSnapshot(outgoing.workspaceId ?? previousWorkspaceId, outgoing);
    stateRef.current = renderedState;
    mountedWorkspaceIdRef.current = workspaceId;
    swapRef.current = null;
    workspaceStateStore.setState(renderedState);
    // eslint-disable-next-line react-hooks/exhaustive-deps -- keyed on the switch only; dispatch owns later updates
  }, [workspaceId]);

  const dispatch = useCallback(
    (action: WorkspaceAction) => {
      recordDispatch(action.type);
      dispatchDepthRef.current += 1;
      try {
        const previous = stateRef.current;
        const contextualAction = action.type === "SESSION_TITLE_ACTIVITY" || action.type === "SESSION_SCREEN_ACTIVITY"
          ? { ...action, observed: action.observed ?? ((getNativeWindowFocused() ?? (typeof document !== "undefined" && typeof document.hasFocus === "function" && document.hasFocus())) && hasRecentObservationInteraction()) }
          : action;
        const preparedAction = withPreMintedActionIds(contextualAction);
        const nextState = workspaceReducer(previous, preparedAction);
        const changed = nextState !== previous;
        stateRef.current = nextState;
        const owningWorkspaceId = nextState.workspaceId ?? mountedWorkspaceIdRef.current;
        if (changed) {
          setHmrWorkspaceState(owningWorkspaceId, nextState);
          setWorkspaceSnapshot(owningWorkspaceId, nextState);
          workspaceStateStore.setState(nextState);
        }

        if (action.type === "ACTIVATE_TAB" || action.type === "FOCUS_PANE" || action.type === "SELECT_WORKTREE") {
          const activeTabId = nextState.layout.activeTabId;
          const activeTab = activeTabId ? nextState.layout.tabs.find((t) => t.id === activeTabId) : undefined;
          if (activeTab && isTerminalTab(activeTab)) {
            const tabLayout = nextState.layout.layoutsByTabId?.[activeTab.id];
            const activeLeafId = tabLayout?.activeLeafId;
            const activeSessionId = activeLeafId ? tabLayout?.sessionIdsByLeafId?.[activeLeafId] : activeTab.sessionId;
            if (activeSessionId) {
              window.dispatchEvent(
                new CustomEvent("ferryx:session-interacted", {
                  detail: { sessionId: activeSessionId },
                }),
              );
            }
          }
        }
      } finally {
        dispatchDepthRef.current -= 1;
      }
    },
    [workspaceStateStore],
  );

  const dispatchToOwner = useCallback((action: WorkspaceAction, owner?: string) => {
    if (!owner || owner === mountedWorkspaceIdRef.current) { dispatch(action); return; }
    const snapshot = getWorkspaceSnapshot(owner);
    if (!snapshot) return;
    const next = workspaceReducer(snapshot, action);
    setWorkspaceSnapshot(owner, next);
    setHmrWorkspaceState(owner, next);
  }, [dispatch]);

  useLayoutEffect(() => {
    localRecoveryAdmissions.set(workspaceId, dispatch);
    setWorkspaceSnapshot(workspaceId, stateRef.current);
    return () => {
      if (localRecoveryAdmissions.get(workspaceId) === dispatch) localRecoveryAdmissions.delete(workspaceId);
    };
  }, [workspaceId, dispatch]);

  useEffect(() => {
    // The live state, not the rendered one: a structure subscriber renders a snapshot whose
    // volatile fields are stale, and stashing that would roll the HMR copy back.
    const live = stateRef.current;
    setHmrWorkspaceState(live.workspaceId ?? workspaceId, live);
  }, [renderedState, workspaceId]);

  useEffect(() => {
    // Native title and bell events carry the BACKEND session id and are emitted by the daemon
    // stream pump, so they arrive for every attached session -- including background tabs whose
    // panes `TerminalSplitView` has unmounted. That is the whole point: the notification exists
    // for the tab the user is NOT watching.
    const locateSession = (state: WorkspaceState, backendSessionId: string) => {
      const session = Object.values(state.sessions).find(
        (candidate) => candidate.backendSessionId === backendSessionId,
      );
      if (!session) return null;
      const tabId = findTabIdForSession(state, session.id);
      if (!tabId) return null;
      return { sessionId: session.id, tabId };
    };

    const resolveSession = (backendSessionId: string) =>
      locateSession(stateRef.current, backendSessionId);

    /**
     * Applies an activity action to a session owned by a project that is not currently mounted.
     *
     * Only one workspace has a live reducer, so without this an agent working in another project
     * would freeze at whatever state it held when the user switched away -- and the sidebar row
     * that now reads snapshots would spin forever. Returns true when the event was consumed.
     */
    const dispatchToParkedWorkspace = (
      backendSessionId: string,
      build: (resolved: { sessionId: string; tabId: string }) => WorkspaceAction,
    ): { workspaceId: string; sessionId: string; tabId: string } | null => {
      const mountedWorkspaceId = stateRef.current.workspaceId ?? mountedWorkspaceIdRef.current;
      for (const [snapshotWorkspaceId, snapshot] of listWorkspaceSnapshots()) {
        if (snapshotWorkspaceId === mountedWorkspaceId) continue;
        const resolved = locateSession(snapshot, backendSessionId);
        if (!resolved) continue;
        const action = build(resolved);
        const isActivityAction = action.type === "SESSION_TITLE_ACTIVITY" || action.type === "SESSION_SCREEN_ACTIVITY";
        const nextState = workspaceReducer(snapshot, isActivityAction ? { ...action, observed: false } : action);
        if (nextState !== snapshot) {
          setWorkspaceSnapshot(snapshotWorkspaceId, nextState);
          setHmrWorkspaceState(snapshotWorkspaceId, nextState);
        }
        return { workspaceId: snapshotWorkspaceId, ...resolved };
      }
      return null;
    };

    /**
     * A PTY exit is emitted for every attached session, including sessions owned by a project the
     * user switched away from. Without routing it into that project's snapshot its agent would
     * keep claiming live work forever, because only the mounted workspace has a live reducer.
     */
    const unsubscribeLifecycle = terminalEventBus.subscribeLifecycle((payload) => {
      const action: WorkspaceAction = {
        type: "SESSION_LIFECYCLE",
        backendSessionId: payload.sessionId,
        lifecycle: mapBackendLifecycle(payload),
        exitCode: payload.exitCode ?? null,
        exitReason: payload.exitReason ?? null,
        incarnation: payload.incarnation ?? null,
        daemonEpoch: payload.daemonEpoch ?? null,
      };
      const session = Object.values(stateRef.current.sessions).find(
        (candidate) => candidate.backendSessionId === payload.sessionId,
      );
      const mountedOwnsSession = Boolean(session);
      const routedToParkedWorkspace = !mountedOwnsSession &&
        dispatchToParkedWorkspace(payload.sessionId, () => action);
      if (!routedToParkedWorkspace) dispatch(action);

      reconcileLoadedLocalRecovery();
    });

    let unlistenTitle: (() => void) | undefined;
    let unlistenAgentState: (() => void) | undefined;
    let unlistenFocus: (() => void) | undefined;
    const fallbackProbesByAgent = new Map<string, { inFlight: boolean; startedAt: number }>();
    let subscribed = true;

    const onSessionInteractedForAttention = (event: Event) => {
      const sessionId = (event as CustomEvent<{ sessionId?: string }>).detail?.sessionId;
      if (!sessionId) return;
      const tabId = findTabIdForSession(stateRef.current, sessionId);
      if (!tabId || !isSessionActivelyObserved(stateRef.current, tabId, sessionId)) return;
      const activity = stateRef.current.activityBySessionId?.[sessionId];
      const isAcknowledgeable = Boolean(
        activity && (activity.state === "done" || activity.state === "waiting" || activity.failed === true || activity.outcome === "error"),
      );
      const needsAck = Boolean(
        activity && (!activity.seen || (activity.completedAtMs != null && (activity.lastSeenAtMs == null || activity.lastSeenAtMs < activity.completedAtMs))),
      );
      if (isAcknowledgeable && needsAck) {
        dispatch({ type: "MARK_SESSION_ACTIVITY_SEEN", sessionId });
      }
    };
    window.addEventListener("ferryx:session-interacted", onSessionInteractedForAttention);

    void onNativeTerminalTitle((payload) => {
      const resolved = resolveSession(payload.sessionId);
      if (!resolved) {
        dispatchToParkedWorkspace(payload.sessionId, (parked) => ({
          type: "SESSION_TITLE_ACTIVITY",
          tabId: parked.tabId,
          sessionId: parked.sessionId,
          title: payload.title,
        }));
        return;
      }
      dispatch({ type: "SESSION_TITLE_ACTIVITY", tabId: resolved.tabId, sessionId: resolved.sessionId, title: payload.title,
        observed: Boolean(getNativeWindowFocused() ?? (typeof document !== "undefined" && typeof document.hasFocus === "function" && document.hasFocus())) });
    })
      .then((unlisten) => {
        if (subscribed) unlistenTitle = unlisten;
        else unlisten();
      })
      .catch(() => undefined);

    void onNativeTerminalAgentState((payload) => {
      const resolved = resolveSession(payload.sessionId);
      let probeTarget: { sessionId: string; ownerWorkspaceId: string; workspaceId: string } | null = null;
      if (!resolved) {
        const parked = dispatchToParkedWorkspace(payload.sessionId, (match) => ({
          type: "SESSION_SCREEN_ACTIVITY",
          tabId: match.tabId,
          sessionId: match.sessionId,
          state: payload.state,
          ruleId: payload.ruleId,
          manifestId: payload.manifestId,
          agentType: payload.agent ?? undefined,
          providerSession: payload.providerSession,
          detail: payload.detail,
          isSnapshot: payload.isSnapshot,
          outcome: payload.outcome,
          kind: payload.kind,
          authoritativeIdentity: payload.authoritativeIdentity,
          stateSource: payload.stateSource,
        }));
        if (!parked) return;
        const parkedSession = getWorkspaceSnapshot(parked.workspaceId)?.sessions[parked.sessionId];
        probeTarget = {
          sessionId: parked.sessionId,
          ownerWorkspaceId: parked.workspaceId,
          workspaceId: parkedSession?.workspaceId ?? parked.workspaceId,
        };
      } else {
        dispatch({
          type: "SESSION_SCREEN_ACTIVITY",
          tabId: resolved.tabId,
          sessionId: resolved.sessionId,
          observed: Boolean(getNativeWindowFocused() ?? (typeof document !== "undefined" && typeof document.hasFocus === "function" && document.hasFocus())),
          state: payload.state,
          ruleId: payload.ruleId,
          manifestId: payload.manifestId,
          agentType: payload.agent ?? undefined,
          providerSession: payload.providerSession,
          detail: payload.detail,
          isSnapshot: payload.isSnapshot,
          outcome: payload.outcome,
          kind: payload.kind,
          authoritativeIdentity: payload.authoritativeIdentity,
          stateSource: payload.stateSource,
        });
        const ownerWorkspaceId = stateRef.current.workspaceId ?? mountedWorkspaceIdRef.current;
        probeTarget = {
          sessionId: resolved.sessionId,
          ownerWorkspaceId,
          workspaceId: stateRef.current.sessions[resolved.sessionId]?.workspaceId ?? ownerWorkspaceId,
        };
      }
      if (
        probeTarget
        && !probeTarget.workspaceId.startsWith("daemon:")
        && !payload.providerSession
        && payload.manifestId
        && PROVIDER_SESSION_PROBE_AGENTS.includes(payload.manifestId)
      ) {
        const discoveryAgent = payload.manifestId === "cursor-agent" ? "cursor" : payload.manifestId;
        // An agent starts new conversations inside the same pane and process (`/new`), so its
        // session id is a live property of the pane rather than a one-shot capture: re-probe on
        // reported transitions instead of latching the first answer. A pane can surface several
        // manifest ids over its lifetime (shared TUI patterns across pi-family agents), so probes
        // are tracked per agent id: a failed probe under one id must not block a more specific id
        // later. This entry only de-duplicates an in-flight probe and rate-limits repeats, because
        // each probe walks the process tree and its open files.
        const targetSessionId = probeTarget.sessionId;
        const probeOwner = probeTarget.ownerWorkspaceId;
        const probeKey = `${targetSessionId}\u0000${discoveryAgent}`;
        const probe = fallbackProbesByAgent.get(probeKey);
        const startedAt = Date.now();
        if (!probe?.inFlight && (!probe || startedAt - probe.startedAt >= PROVIDER_SESSION_PROBE_INTERVAL_MS)) {
          fallbackProbesByAgent.set(probeKey, { inFlight: true, startedAt });
          // The probe can outlive a project switch; its answer belongs to the project that
          // owned the pane when the probe started, not to whichever store is mounted later.
          void discoverAgentProviderSession(payload.sessionId, discoveryAgent)
            .then((id) => {
              if (!id) return;
              dispatchToOwner({
                type: "APPLY_PROVIDER_SESSION",
                sessionId: targetSessionId,
                providerSession: { key: "session_id", id },
                agentType: discoveryAgent,
              }, probeOwner);
            })
            .catch(() => undefined)
            .finally(() => {
              const entry = fallbackProbesByAgent.get(probeKey);
              if (entry) entry.inFlight = false;
              // Settled entries only rate-limit repeats; once past the interval they carry no
              // information, so sweep them instead of keeping one per pane/agent forever.
              const now = Date.now();
              for (const [key, settled] of fallbackProbesByAgent) {
                if (!settled.inFlight && now - settled.startedAt >= PROVIDER_SESSION_PROBE_INTERVAL_MS) {
                  fallbackProbesByAgent.delete(key);
                }
              }
            });
        }
      }
    })
      .then((unlisten) => {
        if (subscribed) unlistenAgentState = unlisten;
        else unlisten();
      })
      .catch(() => undefined);

    void onNativeTerminalFocus((backendSessionId) => {
      const resolved = resolveSession(backendSessionId);
      if (!resolved) return;

      // Native-surface clicks can only originate from panes of the currently visible active
      // layout. A hit that only exists in a parked worktree layout means the event sat in flight
      // across a worktree switch: navigating there would yank the user back to the previous
      // worktree, so it is dropped. A leaf-less hit is a single-pane tab whose lone pane is
      // already that tab's active pane, so it is dropped as well.
      const found = locateSessionAcrossLayouts(stateRef.current, resolved.sessionId);
      if (!found?.leafId || found.worktreePath) return;

      dispatch({ type: "MARK_SESSION_ACTIVITY_SEEN", sessionId: resolved.sessionId });

      const isAlreadyActive =
        stateRef.current.layout.activeTabId === found.tabId &&
        stateRef.current.layout.layoutsByTabId[found.tabId]?.activeLeafId === found.leafId;
      if (!isAlreadyActive) {
        dispatch({ type: "FOCUS_PANE", tabId: found.tabId, leafId: found.leafId });
      }
    })
      .then((unlisten) => {
        if (subscribed) unlistenFocus = unlisten;
        else unlisten();
      })
      .catch(() => undefined);

    return () => {
      subscribed = false;
      window.removeEventListener("ferryx:session-interacted", onSessionInteractedForAttention);
      unsubscribeLifecycle();
      unlistenTitle?.();
      unlistenAgentState?.();
      unlistenFocus?.();
    };
  }, [dispatch, dispatchToOwner]);

  const createSpawnedTab = useCallback(
    async (worktree: Worktree, label?: string, backendOverride?: PreSpawnedBackend, shell?: string, setup?: WorktreeSetupSpawn) => {
      await services.ensureTerminalEvents();
      // The detailed spawn is the only one that reports the session's incarnation and the daemon
      // epoch, and a pane without an incarnation can never form the durable seven-field attach
      // tuple, so its native surface attach fails until reconciliation happens to fill it in.
      // Use the detailed path wherever the transport provides it (the split path already does).
      let daemonEpoch: string | null = backendOverride?.daemonEpoch ?? null;
      let incarnation: string | null = backendOverride?.incarnation ?? null;
      let backendSessionId = backendOverride?.sessionId;
      if (!backendSessionId) {
        // Measured before the spawn: the new tab will fill the focused group's body.
        const grid = await measureFor(services, {
          kind: "newTab",
          groupId: getFocusedGroupId(stateRef.current.layout),
        });
        if (services.spawnTerminalDetailed) {
          const detailed = await spawnDetailedForLogicalAction(services, {
            workspaceId,
            worktree: worktreeIdentity(worktree),
            cwd: worktree.path,
            shell,
            ...(setup?.startup ? { startup: setup.startup } : {}),
            ...initialGridFields(grid),
          });
          backendSessionId = detailed.sessionId;
          daemonEpoch = detailed.daemonEpoch ?? null;
          incarnation = detailed.session?.incarnation ?? null;
        } else {
          backendSessionId = await spawnTerminalForLogicalAction(services, {
            workspaceId,
            worktree: worktreeIdentity(worktree),
            cwd: worktree.path,
            shell,
            ...(setup?.startup ? { startup: setup.startup } : {}),
            ...initialGridFields(grid),
          });
        }
      }
      const sessionId = createId("session");
      const tabId = createId("tab");
      const session: TerminalSession = {
        id: sessionId,
        cwd: worktree.path,
        worktreePath: worktree.path,
        workspaceId,
        worktree: worktreeIdentity(worktree),
        backendSessionId,
        ...(backendOverride?.agentType ? { agentType: backendOverride.agentType } : {}),
        ...(setup ? { setupCommand: setup.command } : {}),
        ...(daemonEpoch !== null ? { daemonEpoch } : {}),
        ...(incarnation !== null ? { incarnation } : {}),
        ...(backendOverride?.attemptGeneration !== undefined
          ? {
              attachTuple: {
                backendSessionId: backendOverride.sessionId,
                incarnation,
                daemonEpoch: daemonEpoch ?? "",
                frontendSessionId: sessionId,
                paneIdentity: sessionId,
                bindingKey: "",
                attemptGeneration: backendOverride.attemptGeneration,
              },
            }
          : {}),
        lifecycle: "working",
        ...(isRemoteWorkspaceId(workspaceId) || isPairedWorkspaceId(workspaceId)
          ? {
              remoteConnectionState: "connected",
              remoteGeneration: 1,
            }
          : {}),
      };
      const tab: TerminalTab = {
        id: tabId,
        label: label ?? nextTabLabel(worktree),
        sessionId,
      };
      return { tab, session };
    },
    [services, workspaceId],
  );

  const openTabBinding = useCallback(
    async (
      worktree: Worktree,
      label?: string,
      backendOverride?: PreSpawnedBackend,
      shell?: string,
      view?: PaneView,
      setup?: WorktreeSetupSpawn,
      options?: OpenTabOptions,
    ): Promise<{ tabId: string; backendSessionId: string | null; typeSetupCommand?: boolean } | null> => {
      const capturedWorktreePath = worktree.path;
      switchDebug("terminal.open.start", {
        workspaceId,
        worktreePath: capturedWorktreePath,
        tabCount: stateRef.current.layout.tabs.length,
        sessionCount: Object.keys(stateRef.current.sessions).length,
        backendOverride: backendOverride?.sessionId ?? null,
      });

      if (backendOverride !== undefined) {
        const binding = await createSpawnedTab(worktree, label, backendOverride, shell, setup);
        // The active project can change while the spawn is in flight; landing this
        // tab now would inject one project's worktree into another's state, and
        // dropping it silently would orphan the backend PTY we just created.
        if (mountedWorkspaceIdRef.current !== workspaceId) {
          if (isRemoteWorkspaceId(workspaceId)) {
            const originSnapshot = getWorkspaceSnapshot(workspaceId);
            if (originSnapshot) {
              if (!originSnapshot.worktrees.some((candidate) => candidate.path === capturedWorktreePath)) {
                dispatchToOwner({ type: "ADD_WORKTREES", worktrees: [worktree] }, workspaceId);
              }
              dispatchToOwner({ type: "ADD_TAB_WITH_SESSION", ...binding, targetWorktreePath: capturedWorktreePath, view }, workspaceId);
              dispatchToOwner({ type: "SELECT_WORKTREE", path: capturedWorktreePath }, workspaceId);
              return { tabId: binding.tab.id, backendSessionId: binding.session.backendSessionId };
            }
          }
          switchDebug("terminal.open.discarded", {
            requestedWorkspaceId: workspaceId,
            mountedWorkspaceId: mountedWorkspaceIdRef.current,
            worktreePath: capturedWorktreePath,
            backendSessionId: binding.session.backendSessionId,
          });
          return null;
        }
        if (!stateRef.current.worktrees.some((candidate) => candidate.path === capturedWorktreePath)) {
          dispatch({ type: "ADD_WORKTREES", worktrees: [worktree] });
        }
        dispatch({ type: "ADD_TAB_WITH_SESSION", ...binding, targetWorktreePath: capturedWorktreePath, view });
        dispatch({ type: "SELECT_WORKTREE", path: capturedWorktreePath });
        switchDebug("terminal.open.complete", {
          workspaceId,
          worktreePath: capturedWorktreePath,
          tabId: binding.tab.id,
          sessionId: binding.session.id,
          backendSessionId: binding.session.backendSessionId,
          tabCount: stateRef.current.layout.tabs.length,
        });
        return { tabId: binding.tab.id, backendSessionId: binding.session.backendSessionId };
      }

      const sessionId = createId("session");
      const tabId = createId("tab");
      const leafId = createId("leaf");
      const isRemote = isRemoteWorkspaceId(workspaceId);
      const isPaired = isPairedWorkspaceId(workspaceId);
      const owningWorkspaceId = workspaceId;
      const effectiveCwd = options?.cwd || worktree.path;
      const session: TerminalSession = {
        id: sessionId,
        cwd: effectiveCwd,
        worktreePath: capturedWorktreePath,
        workspaceId,
        worktree: worktreeIdentity(worktree),
        backendSessionId: null,
        ...(options?.agentType ? { agentType: options.agentType } : {}),
        ...(setup ? { setupCommand: setup.command } : {}),
        lifecycle: "working",
        reconnectLifecycle: "spawning",
      };
      const tab: TerminalTab = {
        id: tabId,
        label: label ?? nextTabLabel(worktree),
        ...(options?.customLabel ? { customLabel: options.customLabel } : {}),
        sessionId,
      };

      const isMountedOwner = mountedWorkspaceIdRef.current === workspaceId;
      const originSnapshot = !isMountedOwner && (isRemote || isPaired)
        ? getWorkspaceSnapshot(workspaceId)
        : null;
      if (!isMountedOwner && !originSnapshot) {
        return null;
      }

      spawningSessionIdsRef.current.add(sessionId);
      if (isMountedOwner) {
        if (!stateRef.current.worktrees.some((candidate) => candidate.path === capturedWorktreePath)) {
          dispatch({ type: "ADD_WORKTREES", worktrees: [worktree] });
        }
        dispatch({ type: "ADD_TAB_WITH_SESSION", tab, session, targetWorktreePath: capturedWorktreePath, view, leafId });
        dispatch({ type: "SELECT_WORKTREE", path: capturedWorktreePath });
      } else if (originSnapshot) {
        if (!originSnapshot.worktrees.some((candidate) => candidate.path === capturedWorktreePath)) {
          dispatchToOwner({ type: "ADD_WORKTREES", worktrees: [worktree] }, workspaceId);
        }
        dispatchToOwner({ type: "ADD_TAB_WITH_SESSION", tab, session, targetWorktreePath: capturedWorktreePath, view, leafId }, workspaceId);
        dispatchToOwner({ type: "SELECT_WORKTREE", path: capturedWorktreePath }, workspaceId);
      }

      let backendSessionId: string | null = null;
      let daemonEpoch: string | null = null;
      let incarnation: string | null = null;
      let spawnedCwd = effectiveCwd;
      let typeSetupCommand = false;
      let typedAgentCommand: string | null = null;
      const requestedStartup = options?.startup ?? setup?.startup ?? undefined;
      const fallbackCommand = options?.fallbackCommand?.trim() ? options.fallbackCommand.trim() : "";
      const attempt = beginConversationAttempt(requestedStartup);

      try {
        if (attempt.closing) await attempt.closing;
        await services.ensureTerminalEvents();
        const grid = await measureFor(services, {
          kind: "newTab",
          groupId: getFocusedGroupId(stateRef.current.layout),
        });
        const inheritFromSessionId = options?.inheritFromSessionId;
        const baseRequest: LogicalSpawnRequest = {
          workspaceId,
          worktree: worktreeIdentity(worktree),
          // A pinned cwd wins over inheritance, so it is left out as for a split; a paired host
          // still needs it to find the worktree.
          cwd: inheritFromSessionId && !isPaired ? null : effectiveCwd,
          ...(inheritFromSessionId ? { inheritFromSessionId } : {}),
          shell,
          ...initialGridFields(grid),
        };
        const runSpawn = async (startup: SpawnTerminalRequest["startup"], request = baseRequest) => {
          if (services.spawnTerminalDetailed) {
            const detailed = await spawnDetailedForLogicalAction(services, {
              ...request,
              ...(startup ? { startup } : {}),
            });
            backendSessionId = detailed.sessionId;
            daemonEpoch = detailed.daemonEpoch ?? null;
            incarnation = detailed.session?.incarnation ?? null;
            spawnedCwd = detailed.session?.cwd ?? spawnedCwd;
          } else {
            backendSessionId = await spawnTerminalForLogicalAction(services, {
              ...request,
              ...(startup ? { startup } : {}),
            });
          }
        };

        try {
          await runSpawn(requestedStartup);
        } catch (error) {
          const unsupported = toIpcError(error).code === "UNSUPPORTED";
          if (unsupported && setup?.startup && !options?.startup) {
            // An older daemon refuses the startup kind: spawn a plain shell and let the caller
            // type the command, as an agent launch does.
            typeSetupCommand = true;
            await runSpawn(undefined);
          } else if (unsupported && fallbackCommand) {
            await runSpawn(undefined);
            typedAgentCommand = fallbackCommand;
          } else if (inheritFromSessionId !== undefined && toIpcError(error).code === "PATH_OUTSIDE_WORKSPACE") {
            // The source shell has left the worktree, where no terminal may start.
            switchDebug("terminal.open.inherit-cwd-outside-worktree", { workspaceId, worktreePath: capturedWorktreePath });
            spawnedCwd = worktree.path;
            await runSpawn(requestedStartup, { ...baseRequest, cwd: worktree.path, inheritFromSessionId: null });
          } else {
            throw error;
          }
        }

        if (!isRemote && !isPaired && mountedWorkspaceIdRef.current !== workspaceId) {
          switchDebug("terminal.open.discarded", {
            requestedWorkspaceId: workspaceId,
            mountedWorkspaceId: mountedWorkspaceIdRef.current,
            worktreePath: capturedWorktreePath,
            backendSessionId,
          });
          dispatchToOwner({ type: "CLOSE_TAB", tabId }, owningWorkspaceId);
          if (backendSessionId) {
            await closeOrphanBackend(backendSessionId, services, session, () => stateRef.current.sessions, attempt.giveUp);
          }
          return null;
        }

        const ownerState = owningWorkspaceId === mountedWorkspaceIdRef.current
          ? stateRef.current
          : getWorkspaceSnapshot(owningWorkspaceId);
        const currentSession = ownerState?.sessions[sessionId];
        if (currentSession && currentSession.backendSessionId === null && backendSessionId) {
          dispatchToOwner({
            type: "REBIND_SESSION_BACKEND",
            sessionId,
            backendSessionId,
            cwd: spawnedCwd,
            clearAgent: false,
            recoveryKey: null,
            ...(daemonEpoch !== null ? { daemonEpoch } : {}),
            ...(incarnation !== null ? { incarnation } : {}),
          }, owningWorkspaceId);
          if (typedAgentCommand) {
            const write = services.writeTerminal ?? tauriIpc.writeTerminal;
            await write({ sessionId: backendSessionId, data: `${typedAgentCommand}\r` }).catch(() => undefined);
            if (view === "chat" && (isRemote || isPaired) && !isPairedProxySessionId(backendSessionId)) {
              dispatchToOwner({
                type: "SET_PANE_VIEW",
                tabId,
                leafId,
                view: "terminal",
              }, owningWorkspaceId);
            }
          }
          switchDebug("terminal.open.complete", {
            workspaceId,
            worktreePath: capturedWorktreePath,
            tabId,
            sessionId,
            backendSessionId,
            tabCount: stateRef.current.layout.tabs.length,
          });
          return { tabId, backendSessionId, typeSetupCommand };
        }

        if (backendSessionId) {
          await closeOrphanBackend(backendSessionId, services, session, () => stateRef.current.sessions, attempt.giveUp);
        }
        return null;
      } catch (error) {
        if (backendSessionId) {
          await closeOrphanBackend(backendSessionId, services, session, () => stateRef.current.sessions, attempt.giveUp);
        }
        if (!isRemote && !isPaired && mountedWorkspaceIdRef.current !== workspaceId) {
          dispatchToOwner({ type: "CLOSE_TAB", tabId }, owningWorkspaceId);
          throw error;
        }
        if (view === "chat" && requestedStartup?.kind === "agentLaunch" && toIpcError(error).code === "UNSUPPORTED") {
          dispatchToOwner({ type: "CLOSE_TAB", tabId }, owningWorkspaceId);
          throw error;
        }
        dispatchToOwner({
          type: "SESSION_BACKEND_UNAVAILABLE",
          sessionId,
          backendSessionId: null,
          spawnFailed: true,
          reason: spawnFailureReason(toIpcError(error)),
        }, owningWorkspaceId);
        throw error;
      } finally {
        spawningSessionIdsRef.current.delete(sessionId);
        void attempt.finish();
      }
    },
    [createSpawnedTab, dispatch, dispatchToOwner, services, workspaceId],
  );

  const openTab = useCallback(
    async (
      worktree: Worktree,
      label?: string,
      backendOverride?: PreSpawnedBackend,
      shell?: string,
      view?: PaneView,
      options?: OpenTabOptions,
    ) => (await openTabBinding(worktree, label, backendOverride, shell, view, undefined, options))?.tabId ?? null,
    [openTabBinding],
  );

  /**
   * Adopts a live backend session (for example one orphaned by a closed secondary window) as a
   * background terminal tab. The pane attaches by backendSessionId through the normal native
   * attach path; nothing is spawned or closed. Returns null when the workspace changed meanwhile,
   * leaving the backend session untouched.
   *
   * The session entry that already points at this backend id is reused. A layout change (parking a
   * worktree, replacing the active layout) drops the tab while the entry survives, and minting a
   * second frontend session for the same PTY would leave two entries owning one daemon session,
   * with the pane's activity and exit routed to whichever one the tab happened to hold.
   */
  const adoptBackendSession = useCallback(
    async (worktree: Worktree, backend: PreSpawnedBackend, label?: string, options?: { activate?: boolean }) => {
      await services.ensureTerminalEvents();
      const survivor = Object.values(stateRef.current.sessions).find(
        (session) =>
          session.backendSessionId === backend.sessionId &&
          // Reusing an entry whose worktree is gone would put the tab nowhere: the
          // survivor's own worktree is not added below.
          stateRef.current.worktrees.some(
            (candidate) => canonicalWorktreeKey(candidate.path) === canonicalWorktreeKey(sessionWorktreePath(session)),
          ),
      );
      const binding = survivor
        ? { tab: { id: createId("tab"), label: label ?? nextTabLabel(worktree), sessionId: survivor.id } satisfies TerminalTab }
        : await createSpawnedTab(worktree, label, backend);
      if (mountedWorkspaceIdRef.current !== workspaceId) return null;
      // The surviving entry remembers the project its PTY was opened in; the tab follows it there so
      // the pane cannot claim to belong to a worktree the process never ran in.
      const tabWorktreePath = (survivor ? sessionWorktreePath(survivor) : "") || worktree.path;
      if (!survivor && !stateRef.current.worktrees.some((candidate) => candidate.path === tabWorktreePath)) {
        dispatch({ type: "ADD_WORKTREES", worktrees: [worktree] });
      }
      const activate = options?.activate === true;
      dispatch({ type: "ADD_TAB_WITH_SESSION", ...binding, targetWorktreePath: tabWorktreePath, activate });
      if (activate) dispatch({ type: "SELECT_WORKTREE", path: tabWorktreePath });
      return binding.tab.id;
    },
    [createSpawnedTab, dispatch, services, workspaceId],
  );
  // A pane agent control spawned as a child of a pane in this window opens beside its parent,
  // attached to the live backend session. Nothing is spawned or closed here.
  const adoptBackendSessionForSpawnRef = useRef(adoptBackendSession);
  adoptBackendSessionForSpawnRef.current = adoptBackendSession;
  useEffect(() => {
    if (!tauriIpc.isTauriRuntime()) return;
    let disposed = false;
    let unlisten: (() => void) | undefined;
    void onAgentSpawned(async (event) => {
      if (event.workspaceId !== workspaceId) return;
      const described = await tauriIpc.describeTerminal(event.sessionId).catch(() => null);
      if (disposed || mountedWorkspaceIdRef.current !== workspaceId) return;
      const plan = planSpawnedAgentAdoption(stateRef.current, event, {
        incarnation: described?.incarnation ?? null,
        targetEpoch: described?.targetEpoch ?? null,
        frontendSessionId: createId("session"),
        newLeafId: createId("pane"),
      });
      switchDebug("agent.spawned.adopt", {
        backendSessionId: event.sessionId,
        reason: plan?.kind ?? "not-here",
      });
      if (!plan) return;
      if (plan.kind === "split") {
        dispatch(plan.action);
        return;
      }
      const worktree = stateRef.current.worktrees.find((candidate) => candidate.path === plan.worktreePath);
      if (worktree) await adoptBackendSessionForSpawnRef.current(worktree, plan.backend, event.name ?? undefined);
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
  }, [dispatch, workspaceId]);

  const sshRearmsRef = useRef(new Map<string, number>());
  const sshRecoveryRef = useRef<ReturnType<typeof startSshRecovery> | null>(null);
  const sshRecoveryKey = useMemo(
    () => Object.values(renderedState.sessions)
      .filter(session => isRemoteWorkspaceId(session.workspaceId) && session.lifecycle !== "exited")
      .sort((a, b) => a.id.localeCompare(b.id))
      .map(session => {
        const worktreeTag = session.worktree ? `${session.worktree.wsId}:${session.worktree.slug}` : "";
        const hostAuthority = `${session.ownerId ?? ""}:${session.daemonEpoch ?? ""}:${session.workspaceId ?? ""}:${worktreeTag}`;
        return `${session.id}:${session.backendSessionId ?? ""}:${session.incarnation ?? ""}:${hostAuthority}`;
      })
      .join("|"),
    [renderedState.sessions],
  );
  useEffect(() => {
    if (!tauriIpc.isTauriRuntime() || !sshRecoveryKey) {
      sshRecoveryRef.current = null;
      return;
    }
    const recovery = startSshRecovery({
      sessions: Object.values(stateRef.current.sessions).filter(
        session => isRemoteWorkspaceId(session.workspaceId) && session.lifecycle !== "exited",
      ),
      dispatch,
      onError: error => console.error("SSH session reconciliation failed:", error),
      rearms: sshRearmsRef.current,
      slowProbeIntervalMs: SSH_PAUSED_PROBE_INTERVAL_MS,
    });
    sshRecoveryRef.current = recovery;
    void recovery.ready.catch(error => console.error("SSH status subscription failed:", error));
    return () => {
      if (sshRecoveryRef.current === recovery) sshRecoveryRef.current = null;
      recovery.stop();
    };
  }, [sshRecoveryKey, dispatch]);

  const askedLastSessions = useMemo(
    () => Object.values(renderedState.sessions).filter((session) => askedLastSession(session) !== null)
      .map((session) => session.id).sort().join("\n"),
    [renderedState.sessions],
  );
  useEffect(() => {
    if (!tauriIpc.isTauriRuntime() || !askedLastSessions) return;
    for (const sessionId of askedLastSessions.split("\n")) {
      const lastBackendSessionId = askedLastSession(stateRef.current.sessions[sessionId]);
      if (lastBackendSessionId === null) continue;
      void askAboutLastSession(lastBackendSessionId).catch((error: unknown): LastSessionAnswer => {
        console.warn("Could not ask what became of an SSH session:", error);
        return { kind: "unknown" };
      }).then((answer) => {
        // The person may have opened a new shell in the pane meanwhile.
        if (askedLastSession(stateRef.current.sessions[sessionId]) !== lastBackendSessionId) return;
        if (answer.kind !== "running") {
          dispatch({ type: "LAST_SESSION_ANSWERED", sessionId, lastBackendSessionId, answer: answer.kind });
          return;
        }
        const { replacement } = answer;
        dispatch({
          type: "REBIND_SESSION_BACKEND", sessionId, backendSessionId: answer.sessionId, recoveryKey: null,
          clearAgent: replacement?.continuity?.state === "interrupted" || replacement?.continuity?.state === "failed",
          ...(replacement ? {
            daemonEpoch: replacement.daemonEpoch, incarnation: replacement.incarnation, continuity: replacement.continuity ?? null,
          } : {}),
        });
      });
    }
  }, [askedLastSessions, dispatch]);

  const splitController = useCallback(
    (session: LocalSplitSession) => {
      const intent = localSplitIntent(session);
      if (!intent) return undefined;
      const readOwner = (): WorkspaceState | undefined => {
        const activeState = stateRef.current;
        if (activeState.sessions[session.id]) return activeState;
        return undefined;
      };
      const updateOwner = (action: WorkspaceAction) => {
        dispatch(action);
      };
      const controller = new LocalSplitLifecycle(
        {
          operation: services.splitOperation ?? tauriIpc.spawnTerminalSplitOperation,
          create: services.splitCreate ?? tauriIpc.spawnTerminalDetailed,
          attach: services.splitAttach ?? tauriIpc.attachTerminal,
          ensureEvents: services.ensureTerminalEvents,
          read: () => readOwner()?.sessions[session.id],
          publish: (next) => updateOwner({ type: "LOCAL_SPLIT_UPDATE", session: next }),
          remove: () => {
            // Ownership ends here: the registry is consulted by the recovery effect below
            // (`hasLocalSplit`) and by `retryLocalSplit`, so leaving a dead id in it makes the
            // session permanently unretryable. `unregisterLocalSplit` had no caller at all.
            unregisterLocalSplit(session.id);
            updateOwner({ type: "LOCAL_SPLIT_REMOVE", sessionId: session.id });
          },
          visible: () => {
            const owner = readOwner();
            const tabId = owner ? findTabIdForSession(owner, session.id) : null;
            return Boolean(owner && tabId && isTabVisible(owner, tabId));
          },
        },
        intent,
      );
      registerLocalSplit(session.id, controller);
      return controller;
    },
    [dispatch, services, workspaceId],
  );

  useEffect(() => {
    for (const session of Object.values(renderedState.sessions)) {
      const intent = localSplitIntent(session);
      if (!intent || hasLocalSplit(session.id)) continue;
      const controller = splitController({ ...session, spawnIntent: intent });
      if (intent.cancelRequested) {
        void controller?.cancel();
      } else if (session.reconnectLifecycle !== "idle") {
        dispatch({
          type: "LOCAL_SPLIT_UPDATE",
          session: {
            ...session,
            spawnIntent: intent,
            reconnectLifecycle: "failed",
            reconnectError: {
              code: "SPAWN_ATTEMPT_TIMEOUT",
              message: "Couldn't confirm that the shell started. Try again.",
              details: { delivery: "ambiguous" },
            },
          },
        });
      }
    }
  }, [renderedState.sessions, splitController, dispatch]);

  const ensureSessionBackends = useCallback(
    async (sessionIds: string[], options?: { fallbackToShell?: boolean }) => {
      const targets = sessionIds.filter((sessionId) => {
        const session = stateRef.current.sessions[sessionId];
        if (
          !session ||
          session.backendSessionId != null ||
          localSplitIntent(session) ||
          session.recoveryState?.phase === "startFailed"
        ) return false;
        if (isRemoteWorkspaceId(session.workspaceId)) return false;
        const isAgent = Boolean(session.agentType || session.providerSession || session.agentSessionId);
        const isReconnecting = session.reconnectLifecycle === "validating" || session.reconnectLifecycle === "spawning" || session.reconnectLifecycle === "binding";
        if (isReconnecting) return false;
        const canReconnect = isAgent && getAgentReconnectAffordance(session, stateRef.current.sessions).canReconnect;
        if (!options?.fallbackToShell && session.lifecycle === "exited" && canReconnect) {
          return false;
        }
        if (spawningSessionIdsRef.current.has(sessionId)) return false;
        return true;
      });
      if (targets.length === 0) return;

      for (const sessionId of targets) {
        spawningSessionIdsRef.current.add(sessionId);
      }

      // Batch spawn (M8): one IPC round trip instead of N per-session invokes when the
      // transport supports it. Per-session fallback keeps mock services working.
      if (services.spawnTerminalsBatch && targets.length > 1) {
        await services.ensureTerminalEvents();
        const places = targets.map((sessionId): SessionPlace =>
          stateRef.current.sessions[sessionId] ?? { workspaceId, worktree: null });
        const requests = await Promise.all(targets.map(async (sessionId) => {
          const session = stateRef.current.sessions[sessionId];
          const startup = resolvePairedStartup(workspaceId);
          const grid = await measureFor(services, { kind: "session", sessionId });
          return {
            workspaceId,
            worktree: session?.worktree ?? null,
            cwd: session?.cwd ?? session?.worktreePath ?? null,
            ...(startup ? { startup } : {}),
            ...initialGridFields(grid),
          };
        }));
        let entries: Array<{ index: number; sessionId: string | null; error: string | null }> = [];
        try {
          entries = await services.spawnTerminalsBatch(requests);
        } catch (batchError) {
          // Batch requests carry no clientRequestId, so the daemon cannot dedupe a retry. When
          // the failure is ambiguous the batch may already have created PTYs; spawning again
          // per session would duplicate them. Only a definite failure falls through.
          if (isAmbiguousRendererTransportError(batchError)) {
            const reason = spawnFailureReason(toIpcError(batchError));
            for (const sessionId of targets) {
              spawningSessionIdsRef.current.delete(sessionId);
              dispatchToOwner({ type: "SESSION_BACKEND_UNAVAILABLE", sessionId, backendSessionId: null, reason }, workspaceId);
            }
            throw batchError;
          }
        }
        if (entries.length > 0) {
          try {
            for (const entry of entries) {
              const sessionId = targets[entry.index];
              if (sessionId === undefined) {
                if (entry.sessionId) {
                  void closeOrphanBackend(entry.sessionId, services, { workspaceId, worktree: null }, () => stateRef.current.sessions);
                }
                continue;
              }
              spawningSessionIdsRef.current.delete(sessionId);
              if (!entry.sessionId) {
                dispatchToOwner({
                  type: "SESSION_BACKEND_UNAVAILABLE",
                  sessionId,
                  backendSessionId: null,
                  reason: spawnFailureReason(toIpcError(entry.error ?? "Terminal spawn failed")),
                }, workspaceId);
                continue;
              }
              const session = stateRef.current.sessions[sessionId];
              // Recovery spawns can outlive a project switch, a pane close, or a newer
              // binding; in each case this PTY has no owner and must not leak.
              if (mountedWorkspaceIdRef.current !== workspaceId || !session || session.backendSessionId != null) {
                // In the background: its layout read must not hold up the panes that follow.
                void closeOrphanBackend(entry.sessionId, services, places[entry.index], () => stateRef.current.sessions);
                continue;
              }
              const isAgent = Boolean(session.agentType || session.providerSession || session.agentSessionId);
              dispatch({
                type: "REBIND_SESSION_BACKEND",
                sessionId,
                backendSessionId: entry.sessionId,
                clearAgent: options?.fallbackToShell || isAgent,
              });
            }
          } finally {
            // Targets the batch result did not cover must become retryable again.
            for (const sessionId of targets) spawningSessionIdsRef.current.delete(sessionId);
          }
          return;
        }
      }

      await Promise.all(
        targets.map(async (sessionId) => {
          try {
            const session = stateRef.current.sessions[sessionId];
            if (!session || session.backendSessionId != null) return;
            await services.ensureTerminalEvents();
            const startup = resolvePairedStartup(workspaceId);
            const grid = await measureFor(services, { kind: "session", sessionId });
            try {
              const backendSessionId = await services.spawnTerminal({
                workspaceId,
                worktree: session.worktree,
                cwd: session.cwd ?? session.worktreePath,
                ...(startup ? { startup } : {}),
                ...initialGridFields(grid),
              });
              // Recovery spawns can outlive a project switch, a pane close, or a newer
              // binding; in each case this PTY has no owner and must not leak.
              const current = stateRef.current.sessions[sessionId];
              if (mountedWorkspaceIdRef.current !== workspaceId || !current || current.backendSessionId != null) {
                await closeOrphanBackend(backendSessionId, services, session, () => stateRef.current.sessions);
                return;
              }
              const isAgent = Boolean(current.agentType || current.providerSession || current.agentSessionId);
              dispatch({
                type: "REBIND_SESSION_BACKEND",
                sessionId,
                backendSessionId,
                clearAgent: options?.fallbackToShell || isAgent,
              });
            } catch (spawnError) {
              dispatch({
                type: "SESSION_BACKEND_UNAVAILABLE",
                sessionId,
                backendSessionId: null,
                reason: spawnFailureReason(toIpcError(spawnError)),
              });
              throw spawnError;
            }
          } finally {
            // Let the caller surface registration/host failures, while allowing retry.
            spawningSessionIdsRef.current.delete(sessionId);
          }
        }),
      );
    },
    [dispatch, dispatchToOwner, services, workspaceId],
  );

  const ensureTabForWorktreeOnce = useCallback(
    async (worktree: Worktree, options?: { allowCreate?: boolean; openNew?: (worktree: Worktree) => Promise<string | null> }) => {
      const openNew = options?.openNew ?? ((target: Worktree) => openTab(target));
      const allowCreate = options?.allowCreate ?? true;
      const restoreStatus = getWorkspaceRestoreStatus(workspaceId);
      const isRestoring = restoreStatus === "loading";
      const effectiveAllowCreate = allowCreate && !isRestoring;
      const snapshot = stateRef.current;
      // A click on a worktree whose shell is still running must re-attach that session instead of
      // spawning a second shell in the same directory. Remote and paired workspaces have no local
      // daemon inventory to adopt from (`openUnlessShared` asks their machine); a failed
      // listing is treated as "unknown" and also spawns, which is the previous behaviour.
      const tryAdoptRunningSession = async (): Promise<string | null> => {
        if (isRemoteWorkspaceId(workspaceId) || isPairedWorkspaceId(workspaceId)) return null;
        if (typeof services.listTerminalSessions !== "function") return null;
        let live: TerminalSessionSummary[];
        try {
          live = await services.listTerminalSessions();
        } catch (error: unknown) {
          switchDebug("worktree.ensure.adopt-list-failed", {
            workspaceId,
            worktreePath: worktree.path,
            error: error instanceof Error ? error.message : String(error),
          });
          return null;
        }
        const candidate = planWorktreeSessionAdoption(worktree.path, stateRef.current, live);
        if (!candidate) return null;
        switchDebug("worktree.ensure.adopt", {
          workspaceId,
          worktreePath: worktree.path,
          backendSessionId: candidate.backend.sessionId,
        });
        try {
          return await adoptBackendSession(candidate.worktree, candidate.backend, undefined, { activate: true });
        } catch (error: unknown) {
          switchDebug("worktree.ensure.adopt-failed", {
            workspaceId,
            worktreePath: worktree.path,
            backendSessionId: candidate.backend.sessionId,
            error: error instanceof Error ? error.message : String(error),
          });
          return null;
        }
      };
      /**
       * Opens a new shell, except where the machine of an SSH or paired project already has terminals:
       * the layout sync shows those. A worktree made just now (`options.openNew`) has none.
       */
      const openUnlessShared = async (): Promise<string | null> => {
        const read = services.readSharedLayout;
        if (!read || options?.openNew || (!isRemoteWorkspaceId(workspaceId) && !isPairedWorkspaceId(workspaceId))) return openNew(worktree);
        const isShared = await hasSharedTerminals(workspaceId, worktree, stateRef.current.worktrees.map(({ path }) => path), read);
        const { activeWorktreePath, layout } = stateRef.current;
        // The person went on to another place, or the terminals came in, while the machine answered.
        if (mountedWorkspaceIdRef.current !== workspaceId || activeWorktreePath !== worktree.path) return null;
        if (layout.tabs.length > 0) return layout.activeTabId ?? layout.tabs[0].id;
        return isShared ? null : openNew(worktree);
      };
      switchDebug("worktree.ensure.start", {
        workspaceId,
        requestedPath: worktree.path,
        activeWorktreePath: snapshot.activeWorktreePath,
        allowCreate,
        activeTabCount: snapshot.layout.tabs.length,
        activeTabIds: snapshot.layout.tabs.map((tab) => tab.id),
        parkedTabCount: snapshot.worktreeLayouts?.[worktree.path]?.tabs.length ?? 0,
        sessionCount: Object.keys(snapshot.sessions).length,
      });
      if (snapshot.activeWorktreePath === worktree.path) {
        const hasValidActiveTab = Boolean(
          snapshot.layout.activeTabId &&
            snapshot.layout.tabs.some((tab) => tab.id === snapshot.layout.activeTabId),
        );
        const activeTab = snapshot.layout.tabs.find(
          (tab) => isTerminalTab(tab) && sessionWorktreePath(snapshot.sessions[tab.sessionId]) === worktree.path,
        ) ?? snapshot.layout.tabs[0];
        if (activeTab) {
          if (isTerminalTab(activeTab)) {
            const activeSession = snapshot.sessions[activeTab.sessionId];
            if (activeSession && activeSession.backendSessionId === null && isPairedWorkspaceId(activeSession.workspaceId)) {
              void ensureSessionBackends([activeSession.id], { fallbackToShell: true });
            }
          }
          if (hasValidActiveTab) {
            switchDebug("worktree.ensure.skipped", {
              workspaceId,
              worktreePath: worktree.path,
              activeTabId: snapshot.layout.activeTabId,
            });
            return snapshot.layout.activeTabId;
          }
          switchDebug("worktree.ensure.active-tab", {
            workspaceId,
            worktreePath: worktree.path,
            tabId: activeTab.id,
          });
          dispatch({ type: "ACTIVATE_TAB", tabId: activeTab.id });
          return activeTab.id;
        }
        if (!effectiveAllowCreate) {
          switchDebug("worktree.ensure.empty-no-create", {
            workspaceId,
            worktreePath: worktree.path,
          });
          return null;
        }
        switchDebug("worktree.ensure.create-active", {
          workspaceId,
          worktreePath: worktree.path,
        });
        if (!isRemoteWorkspaceId(workspaceId) && !isPairedWorkspaceId(workspaceId)) {
          const adoptedActive = await tryAdoptRunningSession();
          if (adoptedActive !== null) return adoptedActive;
        }
        return openUnlessShared();
      }

      const selectWorktreeImmediately = () => {
        if (!stateRef.current.worktrees.some((candidate) => candidate.path === worktree.path)) {
          dispatch({ type: "ADD_WORKTREES", worktrees: [worktree] });
        }
        dispatch({ type: "SELECT_WORKTREE", path: worktree.path });
      };

      const parkedLayout = snapshot.worktreeLayouts?.[worktree.path];
      if (parkedLayout && parkedLayout.tabs.length > 0) {
        switchDebug("worktree.ensure.restore-parked", {
          workspaceId,
          worktreePath: worktree.path,
          parkedTabCount: parkedLayout.tabs.length,
          parkedActiveTabId: parkedLayout.activeTabId,
        });
        selectWorktreeImmediately();
        const activeTabId = parkedLayout.activeTabId ?? parkedLayout.tabs[0]?.id;
        if (activeTabId) {
          dispatch({ type: "ACTIVATE_TAB", tabId: activeTabId });
          const activeTab = parkedLayout.tabs.find((t) => t.id === activeTabId);
          if (activeTab && isTerminalTab(activeTab)) {
            const activeSession = snapshot.sessions[activeTab.sessionId];
            if (activeSession && activeSession.backendSessionId === null && isPairedWorkspaceId(activeSession.workspaceId)) {
              void ensureSessionBackends([activeSession.id], { fallbackToShell: true });
            }
          }
          return activeTabId;
        }
        return parkedLayout.tabs[0].id;
      }

      const existingInCurrent = snapshot.layout.tabs.find(
        (tab) => isTerminalTab(tab) && sessionWorktreePath(snapshot.sessions[tab.sessionId]) === worktree.path,
      );
      if (existingInCurrent) {
        switchDebug("worktree.ensure.existing-current", {
          workspaceId,
          worktreePath: worktree.path,
          tabId: existingInCurrent.id,
        });
        selectWorktreeImmediately();
        dispatch({ type: "ACTIVATE_TAB", tabId: existingInCurrent.id });
        if (isTerminalTab(existingInCurrent)) {
          const existingSession = snapshot.sessions[existingInCurrent.sessionId];
          if (existingSession && existingSession.backendSessionId === null && isPairedWorkspaceId(existingSession.workspaceId)) {
            void ensureSessionBackends([existingSession.id], { fallbackToShell: true });
          }
        }
        return existingInCurrent.id;
      }

      if (!effectiveAllowCreate) {
        switchDebug("worktree.ensure.empty-no-create", {
          workspaceId,
          worktreePath: worktree.path,
        });
        return null;
      }

      if (!isRestoring && snapshot.activeWorktreePath !== worktree.path) {
        selectWorktreeImmediately();
      }

      switchDebug("worktree.ensure.create-new", {
        workspaceId,
        worktreePath: worktree.path,
      });
      if (!isRemoteWorkspaceId(workspaceId) && !isPairedWorkspaceId(workspaceId)) {
        const adoptedNew = await tryAdoptRunningSession();
        if (adoptedNew !== null) return adoptedNew;
      }
      return openUnlessShared();
    },
    [adoptBackendSession, dispatch, openTab, services, workspaceId],
  );

  // A click and a refresh can ensure the same worktree before the first spawn lands its tab;
  // share the in-flight result instead of spawning a second backend session and tab.
  const ensureInFlightRef = useRef(new Map<string, Promise<string | null>>());
  const ensureTabForWorktree = useCallback(
    (worktree: Worktree, options?: { allowCreate?: boolean }): Promise<string | null> => {
      const key = `${workspaceId}\u0000${worktree.path}\u0000${options?.allowCreate ?? true}`;
      const inFlight = ensureInFlightRef.current;
      const existing = inFlight.get(key);
      if (existing) return existing;
      const pending = ensureTabForWorktreeOnce(worktree, options);
      inFlight.set(key, pending);
      const release = () => {
        if (inFlight.get(key) === pending) inFlight.delete(key);
      };
      void pending.then(release, release);
      return pending;
    },
    [ensureTabForWorktreeOnce, workspaceId],
  );

  /**
   * Like `ensureTabForWorktree`, for a worktree that was just created: only when a new tab is
   * spawned does that shell get the setup step, and the new tab's backend session id is returned.
   * An adopted, parked or existing tab gets nothing and reports `createdBackendSessionId: null`.
   * `typeSetupCommand` is true when the daemon refused the startup and the shell is plain.
   */
  const ensureTabForNewWorktree = useCallback(
    async (worktree: Worktree, setup: WorktreeSetupSpawn): Promise<NewWorktreeTab> => {
      let createdBackendSessionId: string | null = null;
      let typeSetupCommand = false;
      const key = `${workspaceId}\u0000${worktree.path}\u0000true`;
      const inFlight = ensureInFlightRef.current;
      const existing = inFlight.get(key);
      if (existing) return { tabId: await existing, createdBackendSessionId, typeSetupCommand };
      const pending = ensureTabForWorktreeOnce(worktree, {
        openNew: async (target) => {
          const opened = await openTabBinding(target, undefined, undefined, undefined, undefined, setup);
          typeSetupCommand = opened?.typeSetupCommand === true;
          createdBackendSessionId = opened?.backendSessionId ?? null;
          return opened?.tabId ?? null;
        },
      });
      inFlight.set(key, pending);
      const release = () => {
        if (inFlight.get(key) === pending) inFlight.delete(key);
      };
      void pending.then(release, release);
      return { tabId: await pending, createdBackendSessionId, typeSetupCommand };
    },
    [ensureTabForWorktreeOnce, openTabBinding, workspaceId],
  );

  const splitPane = useCallback(
    async (
      tabId: string,
      targetLeafId: string,
      direction: PaneDirection,
      options: SplitPaneOptions = {},
    ): Promise<string | null> => {
      const snapshot = stateRef.current;
      const targetTab = snapshot.layout.tabs.find((candidate) => candidate.id === tabId);
      if (!targetTab) {
        switchDebug("split.pane.refused.non-terminal-tab", { reason: `tab-not-found:${tabId}` });
        return null;
      }
      const targetLayout = snapshot.layout.layoutsByTabId?.[targetTab.id];
      if (!targetLayout || !collectLeafIds(targetLayout.root).includes(targetLeafId)) {
        switchDebug("split.pane.refused.target-leaf-not-in-layout", {
          reason: `targetLeafId=${targetLeafId} layoutPresent=${targetLayout !== undefined} layoutLeaves=${targetLayout ? collectLeafIds(targetLayout.root).join("|") : "-"}`,
        });
        return null;
      }

      // A content-driven split places a browser or remote desktop leaf beside the target. It has
      // no session to clone, so it runs before the source-session guard below, which is what
      // refused every non-terminal split: a browser or remote desktop leaf names no local session.
      // The layout reducer already accepts any content, so nothing else is required.
      if (options.content && options.content.kind !== "terminal") {
        const contentLeafId = createId("leaf");
        // Commit synchronously like the terminal path: the new leaf must exist in the tree before
        // the pane is mounted or measured.
        flushSync(() => {
          dispatch({
            type: "SPLIT_PANE",
            tabId: targetTab.id,
            targetLeafId,
            direction,
            position: options.position,
            newLeafId: contentLeafId,
            content: options.content,
            view: options.view,
          });
        });
        switchDebug("split.pane.dispatched-content", {
          reason: `tabId=${targetTab.id} targetLeafId=${targetLeafId} kind=${options.content.kind} newLeafId=${contentLeafId}`,
        });
        return contentLeafId;
      }

      // A split clones the pane it targets, not the tab: a terminal pane inside a browser or file
      // tab splits exactly like one inside a terminal tab, and a browser pane leaf is refused
      // because it holds no session to inherit.
      const sourceLocalSessionId =
        targetLayout.sessionIdsByLeafId[targetLeafId] ?? (isTerminalTab(targetTab) ? targetTab.sessionId : "");
      const sourceSession = sourceLocalSessionId ? snapshot.sessions[sourceLocalSessionId] : undefined;
      if (!sourceSession) {
        switchDebug("split.pane.refused.source-session-missing", {
          reason: `sourceLocalSessionId=${sourceLocalSessionId} tabKind=${targetTab.kind} tabId=${targetTab.id}`,
        });
        return null;
      }
      const continueStartup = options.startup?.kind === "agentContinue" ? options.startup : null;
      if (continueStartup && continuationUnknownHeld(continueStartup)) {
        switchDebug("split.pane.refused.continuation-unknown", {
          reason: `sourceLocalSessionId=${sourceLocalSessionId} mode=${continueStartup.mode}`,
        });
        return null;
      }

      const localSessionId = createId("session");
      const newLeafId = createId("leaf");
      // The reliable local split creates a plain shell only: its prepare and create stages refuse a
      // `startup` (src-tauri ipc/terminal.rs), so an agent continuation takes the spawn path below,
      // which resolves the startup itself. Routing it here failed every "Continue in new pane".
      const reliableLocal =
        !options.startup &&
        !isRemoteWorkspaceId(sourceSession.workspaceId || workspaceId) &&
        !isPairedWorkspaceId(sourceSession.workspaceId || workspaceId);
      const session: LocalSplitSession = {
        id: localSessionId,
        ...(options.agentType ? { agentType: options.agentType } : {}),
        cwd: sourceSession.cwd,
        worktreePath: sessionWorktreePath(sourceSession),
        workspaceId: sourceSession.workspaceId || workspaceId,
        worktree: sourceSession.worktree,
        backendSessionId: null,
        lifecycle: "working",
        reconnectLifecycle: "spawning",
        ...(reliableLocal ? { reconnectRequestId: crypto.randomUUID() } : {}),
      };
      if (reliableLocal && session.reconnectRequestId) {
        session.spawnIntent = {
          requestId: session.reconnectRequestId,
          prepared: null,
          cancelRequested: false,
          generation: 0,
          createSent: false,
        };
      }

      // Commit synchronously so the new leaf's pane is laid out before its PTY size is measured.
      flushSync(() => {
        dispatch({
          type: "SPLIT_PANE",
          tabId: targetTab.id,
          targetLeafId,
          direction,
          position: options.position,
          newLeafId,
          content: options.content,
          view: options.view,
          session,
        });
      });
      switchDebug("split.pane.dispatched", {
        reason: `tabId=${targetTab.id} targetLeafId=${targetLeafId} direction=${direction} newLeafId=${newLeafId}`,
      });

      const grid = await measureFor(services, { kind: "session", sessionId: localSessionId });

      if (session.spawnIntent) {
        const controller = splitController(session);
        await controller?.run({
          workspaceId: session.workspaceId,
          worktree: session.worktree,
          inheritFromSessionId: sourceSession.backendSessionId,
          ...(options.startup ? { startup: options.startup } : {}),
          ...initialGridFields(grid),
        });
        const created = stateRef.current.sessions[localSessionId];
        if (continueStartup && created?.reconnectError && continuationOutcomeUnknown(created.reconnectError)) {
          holdContinuationUnknown(continueStartup);
        }
        return newLeafId;
      }

      let backendSessionId: string | null = null;
      let daemonEpoch: string | null = null;
      let incarnation: string | null = null;
      let inheritedCwd = sourceSession.cwd;
      // Pin the owner before the first await: a project switch mid-spawn must still land
      // the binding (or the failure) on the workspace that owns this pane.
      const targetWorkspaceId = sourceSession.workspaceId || workspaceId;
      const isRemote = isRemoteWorkspaceId(workspaceId) || isRemoteWorkspaceId(sourceSession.workspaceId);
      const isPaired = isPairedWorkspaceId(targetWorkspaceId);
      const owningWorkspaceId = isRemote ? targetWorkspaceId : mountedWorkspaceIdRef.current;
      const agentLaunchFallbackCommand =
        options.startup?.kind === "agentLaunch" && !options.startup.accountId
          ? [options.startup.command, ...(options.startup.args ?? [])].join(" ").trim()
          : "";
      let typedAgentCommand: string | null = null;
      try {
        await services.ensureTerminalEvents();
        if (services.spawnTerminalDetailed) {
          // CWD inheritance (M9): one IPC round trip — the daemon resolves the source
          // pane's live working directory server-side and returns it in the response.
          const baseRequest = {
            workspaceId: targetWorkspaceId,
            worktree: sourceSession.worktree,
            cwd: isPaired ? sourceSession.cwd : null,
            inheritFromSessionId: sourceSession.backendSessionId,
            ...initialGridFields(grid),
          };
          let result;
          try {
            result = await spawnDetailedForLogicalAction(services, {
              ...baseRequest,
              ...(options.startup ? { startup: options.startup } : {}),
            });
          } catch (error) {
            if (!agentLaunchFallbackCommand || toIpcError(error).code !== "UNSUPPORTED") throw error;
            // Older remote hosts lacking sessionAgentLaunchV1 refuse AgentLaunch: fall back to a
            // plain shell and type the agent command, matching handleNewChat's fallback.
            result = await spawnDetailedForLogicalAction(services, baseRequest);
            typedAgentCommand = agentLaunchFallbackCommand;
          }
          backendSessionId = result.sessionId;
          daemonEpoch = result.daemonEpoch ?? null;
          incarnation = result.session?.incarnation ?? null;
          inheritedCwd = result.session?.cwd ?? inheritedCwd;
        } else {
          // Mock/test services without detailed spawn: resolve live cwd explicitly.
          let liveCwd = sourceSession.cwd;
          if (sourceSession.backendSessionId) {
            try {
              liveCwd = (await services.getTerminalCwd(sourceSession.backendSessionId)) ?? sourceSession.cwd;
            } catch {
              liveCwd = sourceSession.cwd;
            }
          }
          inheritedCwd = liveCwd;
          const baseRequest = {
            workspaceId: targetWorkspaceId,
            worktree: sourceSession.worktree,
            cwd: liveCwd,
            ...initialGridFields(grid),
          };
          try {
            backendSessionId = await spawnTerminalForLogicalAction(services, {
              ...baseRequest,
              ...(options.startup ? { startup: options.startup } : {}),
            });
          } catch (error) {
            if (!agentLaunchFallbackCommand || toIpcError(error).code !== "UNSUPPORTED") throw error;
            backendSessionId = await spawnTerminalForLogicalAction(services, baseRequest);
            typedAgentCommand = agentLaunchFallbackCommand;
          }
        }

        const ownerState = owningWorkspaceId === mountedWorkspaceIdRef.current
          ? stateRef.current
          : getWorkspaceSnapshot(owningWorkspaceId);
        const currentSession = ownerState?.sessions[localSessionId];
        if (currentSession && currentSession.backendSessionId === null) {
          dispatchToOwner({
            type: "REBIND_SESSION_BACKEND",
            sessionId: localSessionId,
            backendSessionId,
            cwd: inheritedCwd,
            // The pane's first backend replaces no process, so the agent it was split to run stays.
            clearAgent: false,
            ...(daemonEpoch !== null ? { daemonEpoch } : {}),
            ...(incarnation !== null ? { incarnation } : {}),
          }, owningWorkspaceId);
          if (typedAgentCommand) {
            const write = services.writeTerminal ?? tauriIpc.writeTerminal;
            await write({ sessionId: backendSessionId, data: `${typedAgentCommand}\r` }).catch(() => undefined);
            // If an older remote/paired host spawned a non-proxied shell, switch the split leaf
            // to terminal view so it does not sit behind a broken chat overlay.
            if (options.view === "chat" && (isRemote || isPaired) && !isPairedProxySessionId(backendSessionId)) {
              dispatchToOwner({
                type: "SET_PANE_VIEW",
                tabId: targetTab.id,
                leafId: newLeafId,
                view: "terminal",
              }, owningWorkspaceId);
            }
          }
        } else {
          await closeOrphanBackend(backendSessionId, services, sourceSession, () => stateRef.current.sessions);
        }
      } catch (error) {
        if (continueStartup && continuationOutcomeUnknown(error)) holdContinuationUnknown(continueStartup);
        if (backendSessionId) {
          await closeOrphanBackend(backendSessionId, services, sourceSession, () => stateRef.current.sessions);
        }
        if (options.view === "chat" && options.startup?.kind === "agentLaunch" && toIpcError(error).code === "UNSUPPORTED") {
          dispatchToOwner({ type: "CLOSE_PANE", tabId: targetTab.id, leafId: newLeafId }, owningWorkspaceId);
          throw error;
        }
        dispatchToOwner({
          type: "SESSION_BACKEND_UNAVAILABLE",
          sessionId: localSessionId,
          backendSessionId: null,
          spawnFailed: true,
          reason: spawnFailureReason(toIpcError(error)),
        }, owningWorkspaceId);
        throw error;
      }
      return newLeafId;
    },
    [dispatchToOwner, services, workspaceId, splitController],
  );

  const moveTabToGroup = useCallback(
    (sourceTabId: string, targetGroupId: string, targetIndex?: number) => {
      dispatch({ type: "MOVE_TAB_TO_GROUP", sourceTabId, targetGroupId, targetIndex });
    },
    [dispatch],
  );

  const moveTabToSplit = useCallback(
    (
      sourceTabId: string,
      targetGroupId: string,
      direction: PaneDirection,
      position: "first" | "second" = "second",
      targetPane?: { tabId: string; leafId: string },
    ) => {
      if (targetPane) {
        dispatch({
          type: "MOVE_TAB_TO_PANE_SPLIT",
          sourceTabId,
          targetTabId: targetPane.tabId,
          targetLeafId: targetPane.leafId,
          direction,
          position,
        });
      } else {
        dispatch({ type: "MOVE_TAB_TO_SPLIT", sourceTabId, targetGroupId, direction, position });
      }
    },
    [dispatch],
  );

  const detachPaneToTab = useCallback(
    (sourceTabId: string, leafId: string, targetGroupId?: string, targetIndex?: number) => {
      const snapshot = stateRef.current;
      const sourceTab = snapshot.layout.tabs.find((tab) => tab.id === sourceTabId);
      const sourceLayout = snapshot.layout.layoutsByTabId[sourceTabId];
      if (!sourceTab || !sourceLayout || collectLeafIds(sourceLayout.root).length <= 1) return null;
      const sessionId = sourceLayout.sessionIdsByLeafId[leafId] ?? "";
      const content =
        sourceLayout.contentsByLeafId?.[leafId] ?? (sessionId ? createTerminalPaneContent(sessionId) : undefined);
      const newTabId = createId("tab");
      // The detached tab is typed by the leaf it carries, not by the tab it came from: a browser
      // pane dragged out of a terminal split has to come back as a browser tab.
      const newTab = createTabForPaneContent(newTabId, sourceTab.label, content, sessionId, {
        pinned: sourceTab.pinned,
      });
      if (!newTab) return null;
      // A terminal pane can only detach onto a session this store still owns; a pane whose
      // session id is empty carries no ownership to move and is allowed through.
      if (isTerminalTab(newTab) && newTab.sessionId && !snapshot.sessions[newTab.sessionId]) return null;
      dispatch({ type: "DETACH_PANE_TO_TAB", sourceTabId, leafId, newTab, targetGroupId, targetIndex });
      return stateRef.current.layout.tabs.some((tab) => tab.id === newTabId) ? newTabId : null;
    },
    [dispatch],
  );

  const closePanesEverywhere = useCallback(
    (sessionId: string | null, backendSessionId: string | null) => {
      const action: WorkspaceAction = { type: "SESSION_CLOSED", sessionId, backendSessionId };
      dispatch(action);
      for (const [owner] of listWorkspaceSnapshots()) {
        if (owner !== mountedWorkspaceIdRef.current) dispatchToOwner(action, owner);
      }
    },
    [dispatch, dispatchToOwner],
  );

  /** Removes every pane of a closed session, parked worktrees and workspaces included. */
  const removeSessionPanes = useCallback(
    (session: TerminalSession) => {
      // A local split still being cancelled owns its pane until the cancellation settles.
      if (localSplitIntent(session)) return;
      closePanesEverywhere(session.id, session.backendSessionId);
    },
    [closePanesEverywhere],
  );

  /** A user close of a session named only by its daemon id (System Resources "Kill session"). */
  const killSession = useCallback(
    async (backendSessionId: string) => {
      const resume = sshRecoveryRef.current?.suspendSession(backendSessionId);
      try {
        await services.closeTerminal(backendSessionId, { removePanes: true });
      } catch (error) {
        // A session that is already gone is closed; only its panes are left to remove.
        if (toIpcError(error).code !== "SESSION_NOT_FOUND") {
          resume?.();
          throw error;
        }
      }
      terminalEventBus.clearSession(backendSessionId);
      sshRecoveryRef.current?.closeSession(backendSessionId);
      // The reducer matches panes by backend id; no local session id is known here.
      closePanesEverywhere(null, backendSessionId);
    },
    [closePanesEverywhere, services],
  );

  // A retry pressed on another machine reopens a pane here without this window asking.
  useEffect(() => {
    const subscribe = optionalTauriFn("onLocalPanesChanged") as typeof tauriIpc.onLocalPanesChanged | undefined;
    const listening = subscribe?.(() => {
      void followLocalPanes()
        .catch((error: unknown) => switchDebug("pane.rebind.list-failed", { error: String(error) }));
    });
    return () => {
      void listening?.then((unlisten) => unlisten());
    };
  }, []);

  // The daemon sends a close again when an unreachable owner returns; only a refusal comes back.
  useEffect(() => {
    const listening = onPairedCloseRefused((reason) => {
      toastError(
        reason,
        "Couldn't close the session, so it's shown again.",
      );
    });
    return () => {
      void listening.then((unlisten) => unlisten());
    };
  }, []);

  const closeTab = useCallback(
    async (tabId: string) => {
      const snapshot = stateRef.current;
      const closingTab = snapshot.layout.tabs.find((tab) => tab.id === tabId);
      if (!closingTab || closingTab.pinned) return;

      // A tab owns every browser its pane tree renders, whatever the tab's own kind is: a browser
      // tab can host terminal panes, and a terminal tab can host browser panes. Both sides of the
      // mixed split must be torn down together, and the webview only after `CLOSE_TAB` drops the
      // last layout reference to it.
      const closingBrowserIds = collectBrowserIdsForTab(snapshot, tabId);

      const disposableSessions = getDisposableSessionsForTab(snapshot, tabId);
      // Fence SSH recovery synchronously before issuing any backend close so the daemon's
      // closing Disconnected status event cannot trigger an automatic SSH reconnect.
      const resumeRecovery = new Map<TerminalSession, () => void>();
      for (const session of disposableSessions) {
        if (!session.backendSessionId) continue;
        if (closeCanBeRefused(session)) {
          const resume = sshRecoveryRef.current?.suspendSession(session.backendSessionId);
          if (resume) resumeRecovery.set(session, resume);
        } else {
          sshRecoveryRef.current?.closeSession(session.backendSessionId);
        }
      }
      const lastTab = snapshot.layout.tabs.length === 1 && !disposableSessions.some((session) => localSplitIntent(session));
      const awaited = disposableSessions.filter(closeCanBeRefused);
      // The last tab also waits for a healthy local PTY to exit: the next tab needs its writer.
      const errors = await Promise.all(awaited.map((session) => refusedClose(
        lastTab && isHealthyLocalPty(session)
          ? closeBackendSessionAndWait(session, services)
          : closeBackendSession(session, services, { removePanes: true }),
        (error) => showCloseError(error),
      )));
      awaited.forEach((session, index) => {
        if (errors[index] != null) resumeRecovery.get(session)?.();
        else if (session.backendSessionId) sshRecoveryRef.current?.closeSession(session.backendSessionId);
      });
      const refused = awaited.filter((_, index) => errors[index] != null);
      if (refused.length > 0) {
        showCloseError(errors.find((error) => error != null));
        for (const session of awaited) {
          if (!refused.includes(session)) removeSessionPanes(session);
        }
        return;
      }
      dispatch({ type: "CLOSE_TAB", tabId });
      for (const session of disposableSessions) removeSessionPanes(session);
      const rest = disposableSessions.filter((session) => !awaited.includes(session));
      warnRejectedCloses(
        await Promise.allSettled(rest.map((session) => closeBackendSession(session, services, { removePanes: true }))),
        rest,
      );

      // Only after CLOSE_TAB removes the layout references, tear down any collected
      // browser whose id is no longer referenced anywhere.
      await Promise.allSettled(
        [...closingBrowserIds]
          .filter((browserId) => !isBrowserIdReferenced(stateRef.current, browserId))
          .map((browserId) => {
            browserTabNavigation.forget(browserId);
            return closeBrowser(browserId).catch((error: unknown) => {
              console.warn("Failed to close browser webview:", browserId, error);
            });
          }),
      );
      releaseOrphanPreviews(stateRef.current);
    },
    [dispatch, removeSessionPanes, services],
  );

  const closePane = useCallback(
    async (tabId: string, leafId: string) => {
      const snapshot = stateRef.current;
      const tabLayout = snapshot.layout.layoutsByTabId?.[tabId];
      if (!tabLayout) return;
      if (tabLayout.root.type === "leaf") {
        if (tabLayout.root.leafId === leafId) await closeTab(tabId);
        return;
      }

      const closingSessionId = tabLayout.sessionIdsByLeafId[leafId];
      const closingSession = closingSessionId ? snapshot.sessions[closingSessionId] : undefined;
      const closingContent = tabLayout.contentsByLeafId?.[leafId];
      const closingBrowserId = closingContent?.kind === "browser"
        ? (closingContent.browser?.browserId ?? closingContent.browserId ?? "")
        : "";
      // Closing one pane of a split works for every tab kind; the reducer re-types the tab when
      // the closed leaf was its last terminal pane, so `tab.sessionId` never dangles.
      const backendId = closingSession?.backendSessionId;
      const awaited = closingSession != null && closeCanBeRefused(closingSession);
      const resume = awaited && backendId ? sshRecoveryRef.current?.suspendSession(backendId) : undefined;
      if (awaited) {
        const error = await refusedClose(
          closeBackendSession(closingSession, services, { removePanes: true }),
          (late) => showCloseError(late),
        );
        if (error != null) {
          resume?.();
          showCloseError(error);
          return;
        }
      }
      if (backendId) sshRecoveryRef.current?.closeSession(backendId);
      dispatch({ type: "CLOSE_PANE", tabId, leafId });
      if (closingSession) removeSessionPanes(closingSession);
      releaseOrphanPreviews(stateRef.current);
      if (!awaited) await closeBackendSession(closingSession, services, { removePanes: true });
      // Browser pane leaves carry no session; their native child webview must be torn
      // down here once the last layout reference to the browser id is gone.
      if (closingBrowserId && !isBrowserIdReferenced(stateRef.current, closingBrowserId)) {
        browserTabNavigation.forget(closingBrowserId);
        await closeBrowser(closingBrowserId);
      }
    },
    [closeTab, dispatch, removeSessionPanes, services],
  );

  const closeTabs = useCallback(
    async (tabIds: string[]) => {
      for (const tabId of tabIds) await closeTab(tabId);
    },
    [closeTab],
  );

  /**
   * Drops tabs whose sessions now belong to another window. Unlike `closeTab` this never closes
   * a backend session: the daemon PTY keeps running and the new owner attaches to it. Unmounting
   * the pane only detaches its native surface.
   */
  const releaseTabsForMove = useCallback(
    (tabIds: readonly string[]) => {
      for (const tabId of tabIds) dispatch({ type: "CLOSE_TAB", tabId });
    },
    [dispatch],
  );

  const closeOtherTabs = useCallback(
    async (tabId: string) => {
      const snapshot = stateRef.current;
      const group = getGroupForTab(snapshot.layout, tabId);
      const tabs = group ? getTabsForGroup(snapshot.layout, group.id) : [];
      await closeTabs(tabs.filter((tab) => tab.id !== tabId && !tab.pinned).map((tab) => tab.id));
    },
    [closeTabs],
  );

  const closeTabsToRight = useCallback(
    async (tabId: string) => {
      const snapshot = stateRef.current;
      const group = getGroupForTab(snapshot.layout, tabId);
      const tabs = group ? getTabsForGroup(snapshot.layout, group.id) : [];
      const index = tabs.findIndex((tab) => tab.id === tabId);
      if (index < 0) return;
      await closeTabs(tabs.slice(index + 1).filter((tab) => !tab.pinned).map((tab) => tab.id));
    },
    [closeTabs],
  );

  const closeTabsToLeft = useCallback(
    async (tabId: string) => {
      const snapshot = stateRef.current;
      const group = getGroupForTab(snapshot.layout, tabId);
      const tabs = group ? getTabsForGroup(snapshot.layout, group.id) : [];
      const index = tabs.findIndex((tab) => tab.id === tabId);
      if (index < 0) return;
      await closeTabs(tabs.slice(0, index).filter((tab) => !tab.pinned).map((tab) => tab.id));
    },
    [closeTabs],
  );

  // Worktrees the user deleted here: pruning their sessions is a user close, unlike a worktree
  // that merely dropped out of a listing. The project may be another one than the open one. Only the
  // sessions it holds now are marked, so a worktree created again at the same path keeps its own.
  const markWorktreeDeleted = useCallback((worktreePath: string, ownerWorkspaceId: string = workspaceId) => {
    const owner = ownerWorkspaceId === mountedWorkspaceIdRef.current ? stateRef.current : getWorkspaceSnapshot(ownerWorkspaceId);
    const key = canonicalWorktreeKey(worktreePath);
    markDeletedSessions(ownerWorkspaceId, Object.values(owner?.sessions ?? {})
      .filter((session) => canonicalWorktreeKey(sessionWorktreePath(session)) === key)
      .flatMap(deletionIds));
  }, [workspaceId]);

  const registeredProjectsRef = useRef(registeredProjects);
  registeredProjectsRef.current = registeredProjects;

  /**
   * Every worktree listing enters the store here. Null, or an empty listing nobody confirmed, means
   * the owner did not say which worktrees exist: it adds rows and never takes a worktree or pane
   * away. A listing that names worktrees removes the others, except for sessions their owner still
   * holds; when the owner cannot tell which those are, nothing is removed either.
   * Returns the rows the store holds afterwards.
   */
  const syncWorktrees = useCallback(
    async (
      listed: Worktree[] | null,
      options?: { confirmedRemoval?: boolean; root?: Worktree | null },
    ): Promise<Worktree[]> => {
      const unlistedRow = (path: string): Worktree => ({
        ...(isRemoteWorkspaceId(workspaceId) || isPairedWorkspaceId(workspaceId) ? { workspaceId } : {}),
        path, head: "", branch: null, bare: false, detached: false, locked: null, prunable: null,
      });
      const keepKnown = (rows: readonly Worktree[]): Worktree[] => {
        const state = stateRef.current;
        const known = new Set(state.worktrees.map((worktree) => canonicalWorktreeKey(worktree.path)));
        const added: Worktree[] = [];
        const add = (worktree: Worktree) => {
          const key = canonicalWorktreeKey(worktree.path);
          if (known.has(key)) return;
          known.add(key);
          added.push(worktree);
        };
        rows.forEach(add);
        // Tabs restored from a saved layout stay reachable through the worktree they were saved for.
        const shown = Object.entries(state.worktreeLayouts ?? {});
        if (state.activeWorktreePath) shown.unshift([state.activeWorktreePath, state.layout]);
        for (const [path, layout] of shown) {
          if (layout.tabs.length === 0) continue;
          add(unlistedRow(path));
        }
        if (options?.root) {
          const rootKey = canonicalWorktreeKey(options.root.path);
          const root = state.worktrees.find((worktree) => canonicalWorktreeKey(worktree.path) === rootKey);
          // An owner that answered describes the root as the project does now.
          if (root && listed) added.push({ ...options.root, path: root.path });
          else if (known.size === 0) add(options.root);
        }
        if (added.length > 0) dispatch({ type: "ADD_WORKTREES", worktrees: added });
        return stateRef.current.worktrees;
      };
      if (!listed || (listed.length === 0 && !options?.confirmedRemoval)) {
        switchDebug("worktree.sync.unknown-listing", {
          workspaceId,
          sessionCount: Object.keys(stateRef.current.sessions).length,
        });
        return keepKnown([]);
      }
      const validWorktreePaths = new Set(listed.map((worktree) => canonicalWorktreeKey(worktree.path)));
      const isListed = (session: TerminalSession) => validWorktreePaths.has(canonicalWorktreeKey(sessionWorktreePath(session)));
      const deletedHere = deletedWorktreeSessions(workspaceId);
      const isUserDeleted = (session: TerminalSession) => deletionIds(session).some((id) => deletedHere.has(id));
      // A session of a deleted worktree stays stale when a new worktree takes over the path.
      const isStale = (session: TerminalSession) => !isListed(session) || isUserDeleted(session);
      const isElsewhere = isRemoteWorkspaceId(workspaceId) || isPairedWorkspaceId(workspaceId);
      const needsProof = (session: TerminalSession) => isStale(session) && !(isElsewhere && isUserDeleted(session));
      const mountedWorkspaceId = mountedWorkspaceIdRef.current;
      const asked = stateRef.current.sessions;
      let isRetained = (_session: TerminalSession): boolean => false;
      if (Object.values(asked).some(needsProof)) {
        const held = await ownerHeldSessions(
          workspaceId,
          registeredProjectsRef.current.find((project) => project.workspaceId === workspaceId),
          services.listTerminalInventory ?? services.listTerminalSessions,
        ).catch((error: unknown) => {
          switchDebug("worktree.sync.list-failed", {
            workspaceId,
            error: error instanceof Error ? error.message : String(error),
          });
          return null;
        });
        // Another project took the store over while the owner was asked.
        if (mountedWorkspaceIdRef.current !== mountedWorkspaceId) return listed;
        if (!held) return keepKnown(listed);
        // A pane opened or moved to another session meanwhile is not what the owner was asked about.
        isRetained = (session) => needsProof(session) &&
          (asked[session.id]?.backendSessionId !== session.backendSessionId || held(session, isUserDeleted(session)));
      }
      // A session on another machine leaves with its deleted worktree only once its close is accepted:
      // until then its pane stays, and the next listing asks again.
      const notClosed = new Set<string>();
      if (isElsewhere) {
        await Promise.all(Object.values(stateRef.current.sessions)
          .filter((session) => isStale(session) && isUserDeleted(session))
          .map((session) => closeBackendSession(session, services, { removePanes: true }).catch((error: unknown) => {
            if (!isRemoteSessionGoneCode(toIpcError(error).code)) notClosed.add(session.id);
          })));
        if (mountedWorkspaceIdRef.current !== mountedWorkspaceId) return listed;
      }
      const isHeldByOwner = isRetained;
      isRetained = (session) => notClosed.has(session.id) || isHeldByOwner(session);
      const snapshot = stateRef.current;
      const stale = Object.values(snapshot.sessions).filter(isStale);
      const removedSessions = stale.filter((session) => !isRetained(session));
      const retainedSessionIds = stale.filter(isRetained).map((session) => session.backendSessionId ?? session.id);
      const removedLayouts = Object.entries(snapshot.worktreeLayouts ?? {})
        .filter(([path]) => !validWorktreePaths.has(canonicalWorktreeKey(path)))
        .map(([, layout]) => layout);
      if (snapshot.activeWorktreePath && !validWorktreePaths.has(canonicalWorktreeKey(snapshot.activeWorktreePath))) {
        removedLayouts.push(snapshot.layout);
      }
      const browserIds = new Set<string>();
      for (const layout of removedLayouts) {
        for (const tab of layout.tabs) {
          if (tab.kind === "browser") browserIds.add(tab.browserId);
        }
        for (const tabLayout of Object.values(layout.layoutsByTabId)) {
          for (const content of Object.values(tabLayout.contentsByLeafId ?? {})) {
            if (content.kind !== "browser") continue;
            const browserId = content.browser?.browserId ?? content.browserId;
            if (browserId) browserIds.add(browserId);
          }
        }
      }
      // A pane that stays needs its row: without one it can be neither chosen nor saved.
      const heldPaths = new Map(stale.filter((session) => isRetained(session) && !isListed(session)).map((session) => {
        const path = sessionWorktreePath(session);
        return [canonicalWorktreeKey(path), path] as const;
      }));
      // A pane without a worktree path only names its folder, which is no row of its own.
      const held = [...heldPaths].flatMap(([key, path]) => {
        const row = snapshot.worktrees.find((worktree) => canonicalWorktreeKey(worktree.path) === key);
        if (row) return [row];
        const isShown = canonicalWorktreeKey(snapshot.activeWorktreePath ?? "") === key || findWorktreeLayoutEntry(snapshot.worktreeLayouts ?? {}, path);
        return isShown ? [unlistedRow(path)] : [];
      });
      dispatch({ type: "SET_WORKTREES", worktrees: listed, held, retainedSessionIds });
      for (const session of removedSessions) {
        if (isListed(session)) dispatch({ type: "SESSION_CLOSED", sessionId: session.id, backendSessionId: null });
      }
      // Removing a worktree drops its parked layout, file tabs included.
      releaseOrphanPreviews(stateRef.current);
      await Promise.allSettled([
        // A listing never ends a session on another machine.
        ...(isElsewhere ? [] : removedSessions).map((session) =>
          closeBackendSession(session, services, isUserDeleted(session) ? { removePanes: true } : undefined)),
        ...[...browserIds]
          .filter((browserId) => !isBrowserIdReferenced(stateRef.current, browserId))
          .map((browserId) => {
            browserTabNavigation.forget(browserId);
            return closeBrowser(browserId);
          }),
      ]);
      // The saved panes of a project that is not restored yet may still name a marked session.
      if (deletedHere.size > 0 && getWorkspaceRestoreStatus(workspaceId) === "restored") {
        const pending = new Set(Object.values(stateRef.current.sessions).flatMap(deletionIds));
        forgetDeletedSessions(workspaceId, [...deletedHere].filter((id) => !pending.has(id)));
      }
      return stateRef.current.worktrees;
    },
    [dispatch, services, workspaceId],
  );

  const activateTab = useCallback((tabId: string) => dispatch({ type: "ACTIVATE_TAB", tabId }), [dispatch]);
  const reorderTab = useCallback(
    (tabId: string, targetIndex: number) => dispatch({ type: "REORDER_TAB", tabId, targetIndex }),
    [dispatch],
  );
  const renameTab = useCallback(
    (tabId: string, label: string) => dispatch({ type: "RENAME_TAB", tabId, label }),
    [dispatch],
  );
  const setTabPinned = useCallback(
    (tabId: string, pinned: boolean) => {
      dispatch({ type: "SET_TAB_PINNED", tabId, pinned });
      // The pin is the owner saying "keep this row where it is", and the server's unit is the row.
      // Persisting the folded set is what makes the pin survive a restart; the reducer already
      // painted it, so a failed write leaves the visible state and only loses durability.
      const state = stateRef.current;
      const worktreePath = getTabWorktreePath(state, tabId);
      const row = worktreePath ? state.worktrees.find((worktree) => worktree.path === worktreePath) : undefined;
      if (!worktreePath || !row) return;
      const { workspaceId, worktreeKey: key } = worktreeLifecycleIdentity(row, state.workspaceId, renderedLaneOwnerOf(state));
      const transport = declaredLaneLifecycleTransport();
      if (!transport) return;
      void transport
        .writePinTabs({ worktreeKey: key, workspaceId, path: row.path, pinnedTabs: foldTabPin(state.lanePinnedTabs?.[key] ?? [], tabId, pinned) })
        .catch((error: unknown) => {
          console.error("Lane pin write failed; the pin is not durable until the next successful write.", error);
          toastError(error, "Couldn't save the tab pin.");
        });
    },
    [dispatch],
  );

  // ---------------------------------------------------------------------------------------
  // Server-owned lane lifecycle with a client-held undo window
  // ---------------------------------------------------------------------------------------
  const laneUndoTimersRef = useRef(new Map<string, ReturnType<typeof setTimeout>>());
  /**
   * The revision each row had when this window last read it. It rides along with a pending write
   * as `expectedRevision`, so a change made in another window (or by T6's auto-settle) makes this
   * one a 409 the client re-reads instead of a silently lost update.
   */
  const laneRevisionsRef = useRef<Record<string, number>>({});
  const laneArchivedRevisionsRef = useRef<Record<string, number>>({});
  const laneFrameRevisionRef = useRef(0);
  const laneFrameRowsRef = useRef<Record<string, number>>({});
  const laneReadErrorNotifiedRef = useRef(false);
  const laneOrderWritesRef = useRef(new Map<string, Promise<void>>());
  const laneInitialReadSettledRef = useRef(false);
  const laneInitialReadPromiseRef = useRef<Promise<void> | null>(null);
  const laneOrderEverAnsweredRef = useRef(false);
  const laneLastRefreshOkRef = useRef(false);
  const flushPendingOrdersRef = useRef<() => void>(() => undefined);
  // Listings still waiting for an answer, the sequence number of the last one sent, and of the
  // newest one the holder answered: a refusal from a listing older than that is stale.
  const laneListingsInFlightRef = useRef(0);
  const laneListingSentRef = useRef(0);
  const laneListingAnsweredRef = useRef(0);
  // The rows a listing names come from the caller's project inputs, read when the listing is sent.
  const laneListingRef = useRef({ registeredProjects, inactiveProjectWorktrees });
  laneListingRef.current = { registeredProjects, inactiveProjectWorktrees };
  // This machine's id keys local rows; paired rows are keyed by their host's machine id. A found id
  // is kept for the store's lifetime. None yet (no machine identity before a first sign-in) is not
  // kept: the next listing asks again, and so does every account session change. An id that did not
  // answer within the bound is waited for once: later listings go out at once until it answers or
  // the account session changes.
  const resolveSelfMachineId = services.selfMachineId ?? defaultSelfMachineId;
  const selfMachineRef = useRef<{ settled: boolean; timedOut: boolean; machineId: string | null; ready: Promise<void> } | null>(null);
  // Lists again when the owners changed; set by the relist effect below.
  const relistRef = useRef<() => void>(() => undefined);
  const selfMachine = useCallback(() => {
    const current = selfMachineRef.current;
    if (current && !(current.settled && current.machineId === null)) return current;
    const entry = { settled: false, timedOut: false, machineId: null as string | null, ready: Promise.resolve() };
    entry.ready = Promise.resolve().then(resolveSelfMachineId).then(
      (machineId) => { entry.machineId = machineId ?? null; },
      // No machine identity yet (or no IPC): local rows keep their legacy key.
      () => undefined,
    ).finally(() => {
      entry.settled = true;
      // A listing that stopped waiting for this id, or ran before it existed, is sent again with it.
      if (entry.machineId !== null && selfMachineRef.current === entry) relistRef.current();
    });
    selfMachineRef.current = entry;
    return entry;
  }, [resolveSelfMachineId]);
  // The owners the last listing carried, so a refused listing is not resent on every host change.
  const laneListedOwnersRef = useRef<string | null>(null);
  /** The owners a listing sent now would carry; undefined when no row has a known machine. */
  const currentLaneOwners = useCallback((): Record<string, LaneOwner> | undefined => {
    const found = laneOwnersOf(laneListingRef.current.registeredProjects, selfMachineRef.current?.machineId ?? null, remoteHostStore.getState());
    return Object.keys(found).length > 0 ? found : undefined;
  }, []);

  const currentProjectGroups = useCallback(() => {
    const deduped = deduplicateSidebarProjects(
      [...laneListingRef.current.registeredProjects],
      getCachedSshHosts() ?? [],
      remoteHostStore.getState(),
    );
    return groupProjects(deduped);
  }, []);

  const effectiveLifecycleForOutbox = useCallback((current: WorkspaceState): Record<string, LaneLifecycleState> | undefined => {
    const base = current.laneLifecycle;
    const pending = current.lanePending;
    if (!pending || Object.keys(pending).length === 0) return base;
    const merged: Record<string, LaneLifecycleState> = { ...(base ?? {}) };
    for (const [key, entry] of Object.entries(pending)) {
      const next = pendingLaneLifecycleState(entry);
      if (next) merged[key] = next;
    }
    return merged;
  }, []);

  const applyLaneLifecycleModel = useCallback((model: LaneLifecycleModel, fromRead = false, fromReconcile = false) => {
    const rows: Record<string, LaneLifecycleState> = {};
    const pinnedTabs: Record<string, string[]> = {};
    const pullRequests: Record<string, LanePullRequestView | null> = {};
    const revisions: Record<string, number> = {};
    const archivedRevisions: Record<string, number> = {};
    const order: Record<string, string[]> = {};
    for (const section of model.sections) {
      order[section.workspaceId] = section.rows.map((row) => row.worktreeKey);
      for (const row of section.rows) {
        rows[row.worktreeKey] = row.effectiveState;
        pullRequests[row.worktreeKey] = row.pullRequest ?? null;
        revisions[row.worktreeKey] = row.revision;
        if (row.pinnedTabs.length > 0) pinnedTabs[row.worktreeKey] = row.pinnedTabs;
      }
    }
    for (const row of model.archived ?? []) {
      archivedRevisions[row.worktreeKey] = row.revision;
    }
    laneOrderEverAnsweredRef.current = true;
    const rejectedBefore: Record<string, string> = {};
    const projectedSectionsByGroup: Record<string, string> = {};
    const storedOutbox = loadWorktreeOrderOutbox();
    if (Object.keys(storedOutbox).length > 0) {
      const groups = currentProjectGroups();
      const ownerOf = renderedLaneOwnerOf({
        laneKeyFormat: model.keyFormat === QUALIFIED_LANE_KEY_FORMAT ? QUALIFIED_LANE_KEY_FORMAT : stateRef.current.laneKeyFormat,
        laneOwners: stateRef.current.laneOwners,
      });
      for (const [groupId, entry] of Object.entries(storedOutbox)) {
        if (entry.status !== "rejected") continue;
        rejectedBefore[groupId] = entry.writeId;
        const projected = projectOutboxEntry(entry, groups, ownerOf);
        projectedSectionsByGroup[groupId] = projected.sectionId;
      }
    }
    dispatch({
      type: "SET_LANE_LIFECYCLE_MODEL",
      rows,
      pinnedTabs,
      order,
      pullRequests,
      revisions,
      ...(Object.keys(archivedRevisions).length > 0 ? { archivedRevisions } : {}),
      hasArchivedList: model.archived !== undefined,
      modelRevision: model.revision,
      completeSnapshot: true,
      fromReconcile,
      ...(Object.keys(projectedSectionsByGroup).length > 0 ? { projectedSectionsByGroup } : {}),
      ...(model.keyFormat !== undefined ? { keyFormat: model.keyFormat } : {}),
      ...(fromRead ? { frameRevisions: { ...laneFrameRowsRef.current } } : {}),
      clearRejectedSections: true,
    });
    // Only remove rejected entries from localStorage that the reducer actually cleared on an
    // accepted (non-regressed) section update, keeping React state and storage in exact sync.
    const outboxAfter = stateRef.current.laneOrderOutbox;
    for (const [groupId, writeId] of Object.entries(rejectedBefore)) {
      const remaining = outboxAfter?.[groupId];
      if (!remaining || remaining.writeId !== writeId) {
        clearRejectedWorktreeOrderOutboxEntry(groupId);
      }
    }
    laneRevisionsRef.current = stateRef.current.laneRevisions ?? {};
    laneArchivedRevisionsRef.current = stateRef.current.laneArchivedRevisions ?? {};
  }, [currentProjectGroups, dispatch]);

  // Use the existing owner panel channel, independently of whether its panel is visible.
  // Subscribe before the first read; a full row frame needs no refetch and wins a raced read.
  const refreshLaneLifecyclesRef = useRef<() => Promise<void>>(async () => undefined);
  useEffect(() => {
    const subscribe = optionalTauriFn("onSupervisorPanelEvent") as typeof tauriIpc.onSupervisorPanelEvent | undefined;
    if (!subscribe) return;
    let disposed = false;
    let unlisten: (() => void) | undefined;
    void subscribe((event) => {
      if (disposed || event.type !== "panel.lanes" || !isLaneLifecycleModel(event.model)) return;
      laneFrameRevisionRef.current += 1;
      for (const section of event.model.sections) {
        for (const row of section.rows) {
          laneFrameRowsRef.current[row.worktreeKey] = Math.max(laneFrameRowsRef.current[row.worktreeKey] ?? -Infinity, row.revision);
        }
      }
      for (const row of event.model.archived ?? []) {
        laneFrameRowsRef.current[row.worktreeKey] = Math.max(laneFrameRowsRef.current[row.worktreeKey] ?? -Infinity, row.revision);
      }
      applyLaneLifecycleModel(event.model, false, false);
      if (laneListingsInFlightRef.current > 0) return;
      const hasPendingOutbox = Object.values(loadWorktreeOrderOutbox()).some(
        (entry) => entry.status === "pending" || entry.status === "retrying",
      );
      if (!hasPendingOutbox) return;
      if (
        event.model.keyFormat === QUALIFIED_LANE_KEY_FORMAT &&
        !stateRef.current.laneOwners
      ) {
        void refreshLaneLifecyclesRef.current();
        return;
      }
      flushPendingOrdersRef.current();
    }).then((stop) => {
      if (disposed) stop();
      else unlisten = stop;
    }).catch((error: unknown) => console.error("Lane lifecycle event subscription failed.", error));
    return () => { disposed = true; unlisten?.(); };
  }, [applyLaneLifecycleModel]);

  /** Reads the server's lifecycle model once and folds it into state. */
  const refreshLaneLifecycles = useCallback(async () => {
    // Only the desktop shell declares a transport. Other surfaces have no lifecycle endpoint, so a
    // read can only fail; they keep the imported order and paint no error for it.
    const transport = declaredLaneLifecycleTransport();
    if (!transport) {
      // No lifecycle endpoint means no holder to be out of step with.
      laneLastRefreshOkRef.current = true;
      dispatch({ type: "SET_LANE_HOLDER_UNREACHABLE", unreachable: false });
      return;
    }
    const sequence = ++laneListingSentRef.current;
    laneListingsInFlightRef.current += 1;
    try {
      const self = selfMachine();
      // Bounded: a daemon that does not answer `cmd_remote_status` must not keep lane state from
      // loading. The listing then uses legacy keys, and the id relists once it arrives.
      if (!self.settled && !self.timedOut) {
        await settledWithin(self.ready, SELF_MACHINE_ID_WAIT_MS);
        if (!self.settled) self.timedOut = true;
      }
      const owners = currentLaneOwners();
      laneListedOwnersRef.current = JSON.stringify(owners ?? null);
      const listing = laneListingRef.current;
      const identities = renderedLaneIdentities({ ...stateRef.current, laneOwners: owners }, listing.registeredProjects, listing.inactiveProjectWorktrees);
      const frameRevision = laneFrameRevisionRef.current;
      const usedReconcile = Boolean(transport.reconcileIdentities);
      const model = await withTimeout(
        transport.reconcileIdentities ? transport.reconcileIdentities(identities) : transport.read(),
        LANE_LISTING_TIMEOUT_MS,
        "Lane listing",
      );
      laneListingAnsweredRef.current = Math.max(laneListingAnsweredRef.current, sequence);
      laneReadErrorNotifiedRef.current = false;
      laneLastRefreshOkRef.current = true;
      // The owners take effect together with the answer to the listing that carried them, so a row
      // never renders under a canonical key before the hub has copied its legacy state there.
      if (JSON.stringify(stateRef.current.laneOwners ?? null) !== JSON.stringify(owners ?? null)) {
        dispatch({ type: "SET_LANE_OWNERS", owners });
      }
      if (frameRevision === laneFrameRevisionRef.current) applyLaneLifecycleModel(model, true, usedReconcile);
      laneInitialReadSettledRef.current = true;
      flushPendingOrdersRef.current();
    } catch (error) {
      laneInitialReadSettledRef.current = true;
      laneLastRefreshOkRef.current = false;
      // A listing that never answers is given up, so the holder retry is not held by it; the state
      // stays as it was and the next listing tries again.
      if (error instanceof TimeoutError) {
        console.warn("Lane listing did not answer; the next listing tries again.");
        return;
      }
      const code =
        error && typeof error === "object" && typeof (error as { code?: unknown }).code === "string"
          ? (error as { code: string }).code
          : undefined;
      if (code === "SUPERVISOR_STANDBY" || code === "SUPERVISOR_UNAVAILABLE") {
        // A newer listing already got an answer: this refusal no longer describes the holder.
        if (sequence < laneListingAnsweredRef.current) return;
        // Standby with no reachable holder, or the local hub stopped: keep the local order, and let
        // the sidebar footer say it is not synced (no toast: this repeats on every listing). A
        // signed-out desktop whose hub is not running has no holder to be out of step with.
        const unreachable = code === "SUPERVISOR_STANDBY" || getStoredAccountSessionToken() !== null;
        dispatch({ type: "SET_LANE_HOLDER_UNREACHABLE", unreachable });
        return;
      }
      console.error("Lane lifecycle read failed.", error);
      if (!laneReadErrorNotifiedRef.current) {
        laneReadErrorNotifiedRef.current = true;
        toastError(
          error,
          "Couldn't load lane state. Keeping the local sidebar order.",
        );
      }
    } finally {
      laneListingsInFlightRef.current -= 1;
    }
  }, [applyLaneLifecycleModel, currentLaneOwners, dispatch, selfMachine]);

  /**
   * Writes one pending change to the server. Called when the undo window expires and by the
   * explicit second call ("Apply now"); never called while a window is open and never on cancel.
   */
  const commitLaneLifecycle = useCallback(
    async (worktreeKey: string) => {
      const timer = laneUndoTimersRef.current.get(worktreeKey);
      if (timer) clearTimeout(timer);
      laneUndoTimersRef.current.delete(worktreeKey);
      const pending = stateRef.current.lanePending?.[worktreeKey];
      if (!pending) return;
      // A drag inside the undo window moves the row's revision without changing its state.
      const { laneLifecycle, laneRevisions, laneArchivedRevisions } = stateRef.current;
      const currentRev = Math.max(
        laneRevisions?.[worktreeKey] ?? -Infinity,
        laneArchivedRevisions?.[worktreeKey] ?? -Infinity,
      );
      const expectedRevision = (laneLifecycle?.[worktreeKey] ?? "active") === (pending.previous ?? "active") && currentRev > -Infinity
        ? currentRev
        : pending.previousRevision;
      const transport = declaredLaneLifecycleTransport();
      if (!transport) {
        dispatch({ type: "CANCEL_LANE_LIFECYCLE", worktreeKey });
        return;
      }
      try {
        const row = await transport.write({
          worktreeKey,
          workspaceId: pending.workspaceId,
          path: pending.path,
          action: pending.action,
          ...(pending.action === "pin" ? { pinned: true } : {}),
          until: pending.until ?? null,
          expectedRevision,
        });
        laneFrameRevisionRef.current += 1;
        dispatch({
          type: "COMMIT_LANE_LIFECYCLE",
          worktreeKey,
          state: row.effectiveState,
          revision: row.revision,
          pullRequest: row.pullRequest ?? null,
          ...(row.pinnedTabs.length > 0 ? { pinnedTabs: row.pinnedTabs } : {}),
        });
        laneRevisionsRef.current = stateRef.current.laneRevisions ?? {};
        laneArchivedRevisionsRef.current = stateRef.current.laneArchivedRevisions ?? {};
      } catch (error) {
        console.error("Lane lifecycle write failed.", error);
        toastError(
          error,
          "Couldn't save the lane change. Reloading saved state.",
        );
        // The server refused (a raced window) or is unreachable: drop the pending entry so the
        // row shows the server's truth again instead of a change that never landed.
        dispatch({ type: "CANCEL_LANE_LIFECYCLE", worktreeKey });
        void refreshLaneLifecycles();
      }
    },
    [dispatch, refreshLaneLifecycles],
  );

  /**
   * Starts a lifecycle change that the owner can undo for [`LANE_LIFECYCLE_UNDO_MS`].
   *
   * No server call happens here. The server hears about the change only when the timer fires or
   * [`commitLaneLifecycle`] is called again, so a cancel inside the window writes no row at all.
   */
  const beginLaneLifecycle = useCallback(
    (request: { worktreeKey: string; workspaceId: string; path: string; action: LaneLifecycleAction; until?: string | null }) => {
      const { worktreeKey } = request;
      // A second action on the same row commits the first one rather than dropping it silently.
      if (stateRef.current.lanePending?.[worktreeKey]) void commitLaneLifecycle(worktreeKey);
      const previous = stateRef.current.laneLifecycle?.[worktreeKey] ?? null;
      const pending: PendingLaneLifecycle = {
        ...request,
        previous,
        previousRevision: Math.max(
          laneRevisionsRef.current[worktreeKey] ?? 0,
          laneArchivedRevisionsRef.current[worktreeKey] ?? 0,
        ),
        expiresAt: Date.now() + LANE_LIFECYCLE_UNDO_MS,
      };
      dispatch({ type: "BEGIN_LANE_LIFECYCLE", pending });
      const timer = laneUndoTimersRef.current.get(worktreeKey);
      if (timer) clearTimeout(timer);
      laneUndoTimersRef.current.set(
        worktreeKey,
        setTimeout(() => void commitLaneLifecycle(worktreeKey), LANE_LIFECYCLE_UNDO_MS),
      );
    },
    [commitLaneLifecycle, dispatch],
  );

  /**
   * Cancels a change inside its window. This is the whole undo: the timer is cleared and the
   * pending entry removed, so `commitLaneLifecycle` never runs and the transport is never called.
   */
  const cancelLaneLifecycle = useCallback(
    (worktreeKey: string) => {
      const timer = laneUndoTimersRef.current.get(worktreeKey);
      if (timer) clearTimeout(timer);
      laneUndoTimersRef.current.delete(worktreeKey);
      dispatch({ type: "CANCEL_LANE_LIFECYCLE", worktreeKey });
    },
    [dispatch],
  );

  const syncOutboxState = useCallback(() => {
    dispatch({ type: "SET_WORKTREE_ORDER_OUTBOX", outbox: loadWorktreeOrderOutbox() });
  }, [dispatch]);

  const flushGroupOutbox = useCallback(async (groupId: string, waitForInitialRead: boolean): Promise<void> => {
    const transport = declaredLaneLifecycleTransport();
    if (!transport) return;
    if (waitForInitialRead && !laneInitialReadSettledRef.current && laneInitialReadPromiseRef.current) {
      await settledWithin(laneInitialReadPromiseRef.current, LANE_LISTING_TIMEOUT_MS);
    }
    while (true) {
      const entry = readWorktreeOrderOutboxEntry(groupId);
      if (!entry || entry.status === "rejected") return;
      try {
        if (!localWorktreeOrderImported()) {
          await importLocalWorktreeOrderOnce(transport);
        }
        const projected = projectOutboxEntry(
          entry,
          currentProjectGroups(),
          renderedLaneOwnerOf(stateRef.current),
          effectiveLifecycleForOutbox(stateRef.current),
        );
        if (projected.keys.length === 0) {
          removeWorktreeOrderOutboxEntryIfMatches(groupId, entry.writeId);
          syncOutboxState();
          return;
        }
        const returnedModel = await persistLaneOrder(projected.sectionId, projected.keys, transport);
        laneOrderEverAnsweredRef.current = true;
        // Commit the authoritative server order BEFORE removing the outbox overlay so Sidebar,
        // Cmd+1..9, and DesktopSidebarPublisher never flicker back to the pre-drag order.
        let modelSynced = false;
        if (returnedModel) {
          applyLaneLifecycleModel(returnedModel, false, true);
          modelSynced = true;
        } else {
          await refreshLaneLifecycles();
          modelSynced = laneLastRefreshOkRef.current;
        }
        if (!modelSynced) {
          updateWorktreeOrderOutboxEntryIfMatches(groupId, entry.writeId, {
            status: "retrying",
            lastError: "Could not refresh saved worktree order.",
          });
          syncOutboxState();
          return;
        }
        const cleared = removeWorktreeOrderOutboxEntryIfMatches(groupId, entry.writeId);
        syncOutboxState();
        if (!cleared) {
          // A newer drag superseded `entry.writeId` while in-flight; flush it immediately.
          continue;
        }
        return;
      } catch (error) {
        const kind = classifyWorktreeOrderError(error);
        const message = error instanceof Error ? error.message : String(error);
        if (kind === "unsupported") {
          const nextLocal = { ...(stateRef.current.localWorktreeOrder ?? loadWorktreeOrder()), [entry.groupId]: [...entry.sortableIds] };
          persistWorktreeOrderFallback(nextLocal);
          dispatch({ type: "SET_LOCAL_WORKTREE_ORDER", order: nextLocal });
          removeWorktreeOrderOutboxEntryIfMatches(groupId, entry.writeId);
          syncOutboxState();
          return;
        }
        if (kind === "retrying") {
          console.warn("Lane order write deferred to durable outbox; will retry automatically.", error);
          updateWorktreeOrderOutboxEntryIfMatches(groupId, entry.writeId, { status: "retrying", lastError: message });
          syncOutboxState();
          const code =
            error && typeof error === "object" && typeof (error as { code?: unknown }).code === "string"
              ? (error as { code: string }).code
              : undefined;
          if (
            code === "SUPERVISOR_STANDBY" ||
            (code === "SUPERVISOR_UNAVAILABLE" && (getStoredAccountSessionToken() !== null || laneOrderEverAnsweredRef.current))
          ) {
            dispatch({ type: "SET_LANE_HOLDER_UNREACHABLE", unreachable: true });
          }
          return;
        }
        console.error("Lane order write rejected; keeping dragged order visible temporarily.", error);
        updateWorktreeOrderOutboxEntryIfMatches(groupId, entry.writeId, { status: "rejected", lastError: message });
        syncOutboxState();
        return;
      }
    }
  }, [applyLaneLifecycleModel, currentProjectGroups, dispatch, effectiveLifecycleForOutbox, refreshLaneLifecycles, syncOutboxState]);

  const enqueueGroupFlush = useCallback((groupId: string, waitForInitialRead: boolean) => {
    const previous = laneOrderWritesRef.current.get(groupId);
    const locks = services.locks !== undefined ? services.locks : undefined;
    const run = () => withWorktreeOrderFlushLock(
      () => flushGroupOutbox(groupId, waitForInitialRead),
      locks,
    );
    const write = previous ? previous.catch(() => undefined).then(run) : run();
    laneOrderWritesRef.current.set(groupId, write);
    void write.finally(() => {
      if (laneOrderWritesRef.current.get(groupId) === write) {
        laneOrderWritesRef.current.delete(groupId);
      }
    });
  }, [flushGroupOutbox, services.locks]);

  const flushPendingWorktreeOrders = useCallback(() => {
    if (!declaredLaneLifecycleTransport()) return;
    const outbox = loadWorktreeOrderOutbox();
    const pendingEntries = Object.values(outbox)
      .filter((entry) => entry.status === "pending" || entry.status === "retrying")
      .sort((left, right) => left.updatedAtMs - right.updatedAtMs);
    if (pendingEntries.length === 0) return;
    const groups = currentProjectGroups();
    const ownerOf = renderedLaneOwnerOf(stateRef.current);
    const latestBySection = new Map<string, PendingWorktreeOrderEntry>();
    const superseded: PendingWorktreeOrderEntry[] = [];
    for (const entry of pendingEntries) {
      const sectionId = projectOutboxEntry(entry, groups, ownerOf).sectionId;
      const prior = latestBySection.get(sectionId);
      if (prior) superseded.push(prior);
      latestBySection.set(sectionId, entry);
    }
    if (superseded.length > 0) {
      for (const oldEntry of superseded) {
        removeWorktreeOrderOutboxEntryIfMatches(oldEntry.groupId, oldEntry.writeId);
      }
      syncOutboxState();
    }
    for (const entry of latestBySection.values()) {
      if (!laneOrderWritesRef.current.has(entry.groupId)) {
        enqueueGroupFlush(entry.groupId, true);
      }
    }
  }, [currentProjectGroups, enqueueGroupFlush, syncOutboxState]);
  flushPendingOrdersRef.current = flushPendingWorktreeOrders;
  refreshLaneLifecyclesRef.current = refreshLaneLifecycles;

  const reorderWorktrees = useCallback((intent: WorktreeReorderIntent) => {
    const transport = declaredLaneLifecycleTransport();
    const shouldMirrorLocal = !transport || !localWorktreeOrderImported();
    if (shouldMirrorLocal) {
      const nextLocal: WorktreeOrder = {
        ...(stateRef.current.localWorktreeOrder ?? loadWorktreeOrder()),
        [intent.groupId]: [...intent.sortableIds],
      };
      dispatch({ type: "SET_LOCAL_WORKTREE_ORDER", order: nextLocal });
      persistWorktreeOrder(nextLocal);
    }
    if (!transport) return;
    const existingOutbox = loadWorktreeOrderOutbox();
    if (Object.keys(existingOutbox).length > 0) {
      const groups = currentProjectGroups();
      const ownerOf = renderedLaneOwnerOf(stateRef.current);
      for (const other of Object.values(existingOutbox)) {
        if (other.groupId === intent.groupId) continue;
        if (projectOutboxEntry(other, groups, ownerOf).sectionId === intent.sectionId) {
          removeWorktreeOrderOutboxEntryIfMatches(other.groupId, other.writeId);
        }
      }
    }
    const entry = createOutboxEntry(intent, "pending");
    writeWorktreeOrderOutboxEntry(entry);
    syncOutboxState();
    const waitForInitialRead = !laneInitialReadSettledRef.current || !localWorktreeOrderImported();
    enqueueGroupFlush(intent.groupId, waitForInitialRead);
  }, [currentProjectGroups, dispatch, enqueueGroupFlush, syncOutboxState]);

  // Hydrate app-global outbox & local worktree order on mount and synchronize across windows.
  useEffect(() => {
    dispatch({ type: "SET_WORKTREE_ORDER_OUTBOX", outbox: loadWorktreeOrderOutbox() });
    dispatch({ type: "SET_LOCAL_WORKTREE_ORDER", order: loadWorktreeOrder() });
    const unsubOutbox = subscribeWorktreeOrderOutbox(() => {
      dispatch({ type: "SET_WORKTREE_ORDER_OUTBOX", outbox: loadWorktreeOrderOutbox() });
    });
    const unsubLocal = subscribeSidebarPersistence(() => {
      dispatch({ type: "SET_LOCAL_WORKTREE_ORDER", order: loadWorktreeOrder() });
    });
    const onStorage = (event: StorageEvent) => {
      if (event.key === null || event.key.includes("worktreeOrder")) {
        dispatch({ type: "SET_LOCAL_WORKTREE_ORDER", order: loadWorktreeOrder() });
      }
    };
    const onWake = () => {
      if (Object.values(loadWorktreeOrderOutbox()).some((entry) => entry.status === "pending" || entry.status === "retrying")) {
        flushPendingOrdersRef.current();
      }
    };
    window.addEventListener("storage", onStorage);
    window.addEventListener("focus", onWake);
    window.addEventListener("online", onWake);
    return () => {
      unsubOutbox();
      unsubLocal();
      window.removeEventListener("storage", onStorage);
      window.removeEventListener("focus", onWake);
      window.removeEventListener("online", onWake);
    };
  }, [dispatch]);

  useEffect(() => {
    // The one-time handover of the `localStorage` order happens before the first read, so the
    // server's answer already contains it. It self-guards (a `localStorage` marker plus the hub's
    // own `hub_meta` marker) and is a no-op after the first run, so a stale local copy can never
    // overwrite a server order the owner changed since.
    const boot = (async () => {
      try {
        await importLocalWorktreeOrderOnce();
      } catch (error) {
        console.error("Lane order import failed; local order remains authoritative until retry.", error);
      }
      await refreshLaneLifecyclesRef.current();
      flushPendingOrdersRef.current();
    })();
    laneInitialReadPromiseRef.current = boot;
    const timers = laneUndoTimersRef.current;
    return () => {
      for (const timer of timers.values()) clearTimeout(timer);
      timers.clear();
    };
  }, []);
  // A listing can arrive after the one-time import; resolve it before painting lifecycle state.
  useEffect(() => {
    if (state.worktrees.length > 0) void refreshLaneLifecycles();
  }, [state.worktrees, refreshLaneLifecycles]);
  // While no holder answers (or retryable outbox entries wait while a transport is active),
  // list again on a timer: the first answer clears the not-synced line and flushes queued reorders.
  const laneHolderUnreachable = state.laneHolderUnreachable === true;
  const hasRetryingOutbox = useMemo(
    () => Object.values(state.laneOrderOutbox ?? {}).some((entry) => entry.status === "retrying"),
    [state.laneOrderOutbox],
  );
  const shouldRunLaneRetryLoop = laneHolderUnreachable || (
    hasRetryingOutbox && declaredLaneLifecycleTransport() !== null
  );
  const laneRetryLocks = services.locks !== undefined
    ? services.locks
    : (typeof navigator !== "undefined" ? navigator.locks ?? null : null);
  useEffect(() => {
    if (!shouldRunLaneRetryLoop) return;
    const controller = new AbortController();
    const retry = () => new Promise<void>((resolve) => {
      const timer = setInterval(() => {
        // A holder that never answers must not pile up one more pending listing every tick.
        if (laneListingsInFlightRef.current !== 0) return;
        void (async () => {
          if (!localWorktreeOrderImported()) {
            try { await importLocalWorktreeOrderOnce(); } catch { /* retry next tick */ }
          }
          await refreshLaneLifecycles();
          flushPendingWorktreeOrders();
        })();
      }, LANE_HOLDER_RETRY_MS);
      const stop = () => {
        clearInterval(timer);
        resolve();
      };
      if (controller.signal.aborted) stop();
      else controller.signal.addEventListener("abort", stop, { once: true });
    });
    if (!laneRetryLocks) {
      if (isPrimaryWindow()) void retry();
    } else {
      laneRetryLocks.request(LANE_HOLDER_RETRY_LOCK, { signal: controller.signal }, retry).catch((error: unknown) => {
        if (controller.signal.aborted) return;
        console.warn("Lane holder retry lock unavailable", error instanceof Error ? error.message : String(error));
        if (isPrimaryWindow()) void retry();
      });
    }
    return () => controller.abort();
  }, [flushPendingWorktreeOrders, laneRetryLocks, refreshLaneLifecycles, shouldRunLaneRetryLoop]);
  // A project added, or a paired host whose machine id becomes known, changes the identities a
  // listing carries: list again so the hub copies those rows' legacy state before they render.
  useEffect(() => {
    const relist = () => {
      const self = selfMachine();
      if (!self.settled && !self.timedOut) return;
      const owners = JSON.stringify(currentLaneOwners() ?? null);
      if (laneListedOwnersRef.current !== null && laneListedOwnersRef.current !== owners) void refreshLaneLifecycles();
    };
    relistRef.current = relist;
    // A first sign-in during the session can create this machine's identity: read it again, and the
    // answer relists so local rows move to their machine-qualified keys.
    const rereadSelf = () => {
      selfMachineRef.current = null;
      selfMachine();
    };
    relist();
    window.addEventListener(ACCOUNT_SESSION_CHANGED_EVENT, rereadSelf);
    const unsubscribe = remoteHostStore.subscribe(relist);
    return () => {
      window.removeEventListener(ACCOUNT_SESSION_CHANGED_EVENT, rereadSelf);
      unsubscribe();
    };
  }, [currentLaneOwners, refreshLaneLifecycles, registeredProjects, selfMachine]);
  const focusPane = useCallback((tabId: string, leafId: string) => dispatch({ type: "FOCUS_PANE", tabId, leafId }), [dispatch]);
  const setPaneView = useCallback(
    (tabId: string, leafId: string, view: PaneView) => dispatch({ type: "SET_PANE_VIEW", tabId, leafId, view }),
    [dispatch],
  );
  const setSessionExecutionMode = useCallback(
    (sessionId: string, executionMode: PaneExecutionMode) =>
      dispatch({ type: "SET_SESSION_EXECUTION_MODE", sessionId, executionMode }),
    [dispatch],
  );
  /**
   * Pane zoom: the leaf fills its tab's split area and its siblings stay mounted but hidden, so
   * native surfaces and PTY panes survive the toggle. Passing the already-expanded leaf restores
   * the split.
   */
  const togglePaneExpanded = useCallback(
    (tabId: string, leafId: string) => dispatch({ type: "TOGGLE_PANE_EXPANDED", tabId, leafId }),
    [dispatch],
  );
  const setPaneRatio = useCallback(
    (
      tabId: string,
      path: string,
      ratio: number,
      options?: { isolated?: boolean; seam?: ResolvedSeam | null },
    ) =>
      dispatch({
        type: "SET_PANE_RATIO",
        tabId,
        path,
        ratio,
        isolated: options?.isolated,
        seam: options?.seam,
      }),
    [dispatch],
  );
  const setTabGroupRatio = useCallback(
    (path: string, ratio: number) => dispatch({ type: "SET_TAB_GROUP_RATIO", path, ratio }),
    [dispatch],
  );
  const equalizeTabGroupRun = useCallback(
    (path: string) => dispatch({ type: "EQUALIZE_TAB_GROUP_RUN", path }),
    [dispatch],
  );
  const equalizePaneRun = useCallback(
    (tabId: string, path: string) => dispatch({ type: "EQUALIZE_PANE_RUN", tabId, path }),
    [dispatch],
  );
  const swapPanes = useCallback(
    (tabId: string, sourceLeafId: string, targetLeafId: string) => dispatch({ type: "SWAP_PANES", tabId, sourceLeafId, targetLeafId }),
    [dispatch],
  );

  const restoreWorkspace = useCallback(
    (restoredState: WorkspaceState) => dispatch({ type: "RESTORE_WORKSPACE", state: restoredState }),
    [dispatch],
  );

  const updateSessionTitleActivity = useCallback(
    (tabId: string, title: string, explicitSessionId?: string) => {
      const snapshot = stateRef.current;
      const tab = getAllTabs(snapshot).find((candidate) => candidate.id === tabId);
      if (!tab || !isTerminalTab(tab)) return;
      const sessionId = explicitSessionId ?? tab.sessionId;
      if (!snapshot.sessions[sessionId]) return;
      dispatch({ type: "SESSION_TITLE_ACTIVITY", tabId, sessionId, title });
    },
    [dispatch],
  );

  const createBrowserTab = useCallback(
    async (url = "http://localhost:3000", label?: string, options?: { worktreePath?: string; profileId?: string; browserId?: string; opener?: { browserId: string; handle: string }; background?: boolean }) => {
      const capturedWorktreePath = options?.worktreePath ?? stateRef.current.activeWorktreePath ?? undefined;
      const targetWorktree = capturedWorktreePath
        ? stateRef.current.worktrees.find((wt) => wt.path === capturedWorktreePath)
        : getActiveWorktree(stateRef.current);
      const createRequest: Parameters<typeof createBrowser>[0] = {
        browserId: options?.browserId,
        workspaceId,
        worktreePath: targetWorktree?.path,
        url,
        profile: options?.profileId,
        // Created hidden on purpose. The backend has no pane geometry yet, so a visible child
        // webview would be shown at the creation default rect (0,0 800x600) and cover app
        // chrome plus any native terminal underneath until BrowserPane reports real bounds.
        // BrowserPane reveals it once the bounds update is acknowledged.
        visible: false,
      };
      // A popup tab is created linked to the tab that called window.open, so its OAuth
      // callback can be routed back through the host.
      const browserState = options?.opener
        ? await createPopupBrowser(createRequest, options.opener)
        : await createBrowser(createRequest);
      // Landing this tab after a project switch would attach one project's
      // browser to another's layout, and dropping it silently would orphan the
      // webview we just created.
      if (mountedWorkspaceIdRef.current !== workspaceId) {
        // The tab is discarded here, so the webview close has no user-facing surface to fail
        // into; it is still recorded rather than vanishing as a silent no-op.
        await closeBrowser(browserState.browserId).catch((error: unknown) => {
          switchDebug("browser.create.discarded-close.error", {
            browserId: browserState.browserId,
            error: String(error),
          });
        });
        return null;
      }

      const tabId = createId("tab");
      const browserTab: BrowserTab = {
        kind: "browser",
        id: tabId,
        label: label ?? "Browser",
        browserId: browserState.browserId,
        url: browserState.url,
        title: browserState.title,
        loading: browserState.loading,
        canGoBack: browserState.canGoBack,
        canGoForward: browserState.canGoForward,
        engine: browserState.engine,
        zoomFactor: browserState.zoomFactor,
        loadError: browserState.loadError ?? null,
        profileId: browserState.profileId,
        worktreePath: targetWorktree?.path,
      };

      dispatch({
        type: "ADD_TAB_WITH_SESSION",
        tab: browserTab,
        targetWorktreePath: capturedWorktreePath,
        // A background tab (middle-click) lands in the strip without taking focus.
        activate: options?.background ? false : undefined,
      });
      // Browser mode lists every browser tab the layout opens, whichever path opened it.
      registerWorktreeBrowserTab({ tab: browserTab, worktree: targetWorktree, workspaceId }, browserStore);
      return tabId;
    },
    [dispatch, workspaceId],
  );

  const openFilePreviewTab = useCallback(
    (source: FilePreviewSource, request: FilePreviewOpenRequest): string => {
      const snapshot = stateRef.current;
      const sourceWorktreePath = sessionWorktreePath(snapshot.sessions[source.sessionId]);
      const targetWorktreePath = sourceWorktreePath || snapshot.activeWorktreePath;
      // An absolute path names one file whichever session (or the CLI, with no session) asked;
      // only a relative path depends on the requesting session's cwd.
      const absolute = /^(?:\/|\\\\|[a-zA-Z]:[\\/])/.test(request.path);
      const remoteAbsolute = request.remote
        ? /^(?:\/|\\\\|~|[a-zA-Z]:[\\/])/.test(request.remote.path)
        : false;
      const sameFile = (tab: WorkspaceTab) =>
        tab.kind === "file" && (request.remote
          ? tab.remote?.workspaceId === request.remote.workspaceId &&
            tab.remote.path === request.remote.path &&
            (remoteAbsolute ||
              ((tab.remote.cwd ?? null) === (request.remote.cwd ?? null) &&
                (tab.remote.sessionId ?? null) === (request.remote.sessionId ?? null)))
          : !tab.remote && tab.path === request.path && (absolute || tab.backendSessionId === request.backendSessionId));
      const existing = (targetWorktreePath === snapshot.activeWorktreePath ? snapshot.layout.tabs : []).find(sameFile);
      if (existing && existing.kind === "file") {
        retainFilePreview(existing.previewId, source, request);
        dispatch({
          type: "UPDATE_FILE_TAB",
          tabId: existing.id,
          path: request.path,
          remote: request.remote,
          line: request.line,
          col: request.col,
        });
        return existing.id;
      }

      for (const [wtPath, parkedLayout] of Object.entries(snapshot.worktreeLayouts ?? {})) {
        if (sourceWorktreePath && wtPath !== sourceWorktreePath) continue;
        const parkedTab = parkedLayout.tabs.find(sameFile);
        if (parkedTab && parkedTab.kind === "file") {
          dispatch({ type: "SELECT_WORKTREE", path: wtPath });
          retainFilePreview(parkedTab.previewId, source, request);
          dispatch({
            type: "UPDATE_FILE_TAB",
            tabId: parkedTab.id,
            path: request.path,
            remote: request.remote,
            line: request.line,
            col: request.col,
          });
          return parkedTab.id;
        }
      }

      const tabId = createId("tab");
      const label = request.path.split(/[/\\]/).pop() || request.path;
      const tab: FileTab = {
        kind: "file",
        id: tabId,
        label,
        path: request.path,
        backendSessionId: request.backendSessionId,
        line: request.line,
        col: request.col,
        workspaceId: source.workspaceId,
        previewId: tabId,
        ...(request.remote ? { remote: request.remote } : {}),
      };
      retainFilePreview(tabId, source, request);
      dispatch({ type: "ADD_TAB_WITH_SESSION", tab, targetWorktreePath: targetWorktreePath ?? undefined });
      // The stored label stays the basename; TabBar disambiguates duplicates at render time.
      return tabId;
    },
    [dispatch],
  );

  /** Opens (or focuses) the mail client. One mail tab per window: every account lives in it. */
  const openMailTab = useCallback((): string => {
    const existing = stateRef.current.layout.tabs.find((tab) => tab.kind === "mail");
    if (existing) {
      dispatch({ type: "ACTIVATE_TAB", tabId: existing.id });
      return existing.id;
    }
    const tabId = createId("tab");
    const tab: MailTab = { kind: "mail", id: tabId, label: "Mail", sessionId: "" };
    dispatch({ type: "ADD_TAB_WITH_SESSION", tab });
    return tabId;
  }, [dispatch]);

  /** Opens (or focuses) the remote desktop viewer of a paired host in the active layout. */
  const openRemoteDesktopTab = useCallback(
    (hostId: string, label: string): string => {
      const existing = stateRef.current.layout.tabs.find(
        (tab) => tab.kind === "remoteDesktop" && tab.hostId === hostId,
      );
      if (existing) {
        dispatch({ type: "ACTIVATE_TAB", tabId: existing.id });
        return existing.id;
      }
      const tabId = createId("tab");
      const tab: RemoteDesktopTab = { kind: "remoteDesktop", id: tabId, label, hostId, sessionId: "" };
      dispatch({ type: "ADD_TAB_WITH_SESSION", tab });
      return tabId;
    },
    [dispatch],
  );

  useEffect(
    () => onPairedBrowserTitle((page) => dispatch({ type: "SET_REMOTE_BROWSER_TITLE", ...page })),
    [dispatch],
  );

  /** Opens (or focuses) the view of one browser tab running on a paired host. */
  const openRemoteBrowserTab = useCallback(
    (hostId: string, browserId: string, label: string): string => {
      const existing = stateRef.current.layout.tabs.find(
        (tab) => tab.kind === "remoteBrowser" && tab.hostId === hostId && tab.browserId === browserId,
      );
      if (existing) {
        dispatch({ type: "ACTIVATE_TAB", tabId: existing.id });
        return existing.id;
      }
      const tabId = createId("tab");
      const tab: RemoteBrowserTab = { kind: "remoteBrowser", id: tabId, label, title: label, hostId, browserId, sessionId: "" };
      dispatch({ type: "ADD_TAB_WITH_SESSION", tab });
      return tabId;
    },
    [dispatch],
  );

  /**
   * Creates a browser session and places it beside `targetLeafId` as a pane of that tab instead of
   * opening a browser tab of its own. The webview is created hidden: `BrowserPane` reveals it once
   * it reports real bounds, exactly like a browser tab's first paint.
   */
  const openBrowserPane = useCallback(
    async (
      tabId: string,
      targetLeafId: string,
      direction: PaneDirection,
      options: { url?: string; profileId?: string } = {},
    ): Promise<string | null> => {
      const capturedWorktreePath = stateRef.current.activeWorktreePath ?? undefined;
      const targetWorktree = capturedWorktreePath
        ? stateRef.current.worktrees.find((worktree) => worktree.path === capturedWorktreePath)
        : getActiveWorktree(stateRef.current);
      const browserState = await createBrowser({
        workspaceId,
        worktreePath: targetWorktree?.path,
        url: options.url ?? "about:blank",
        profile: options.profileId,
        visible: false,
      });
      if (mountedWorkspaceIdRef.current !== workspaceId) {
        await closeBrowser(browserState.browserId).catch((error: unknown) => {
          switchDebug("browser.pane.discarded-close.error", {
            browserId: browserState.browserId,
            error: String(error),
          });
        });
        return null;
      }
      const content = createBrowserPaneContent({
        browserId: browserState.browserId,
        url: browserState.url,
        title: browserState.title,
        loading: browserState.loading,
        canGoBack: browserState.canGoBack,
        canGoForward: browserState.canGoForward,
        profileId: browserState.profileId,
        worktreePath: targetWorktree?.path,
      });
      await splitPane(tabId, targetLeafId, direction, { content });
      switchDebug("browser.pane.opened", {
        reason: `tabId=${tabId} targetLeafId=${targetLeafId} browserId=${browserState.browserId}`,
      });
      return browserState.browserId;
    },
    [splitPane, workspaceId],
  );

  const adoptBrowserSession = useCallback(
    (
      browserState: BrowserState | BrowserSessionCreatedPayload["browser"],
      targetWorkspaceId?: string | null,
      options?: { activate?: boolean },
    ): string | null => {
      const allTabs = [
        ...stateRef.current.layout.tabs,
        ...Object.values(stateRef.current.worktreeLayouts ?? {}).flatMap((layout) => layout.tabs),
      ];
      if (
        allTabs.some((tab) => tab.kind === "browser" && tab.browserId === browserState.browserId) ||
        isBrowserIdReferenced(stateRef.current, browserState.browserId)
      ) {
        return null;
      }

      const resolvedWorkspaceId = targetWorkspaceId ?? browserState.workspaceId ?? undefined;
      const targetWorktreePathInput = browserState.worktreePath ?? undefined;

      const matchedByWorkspaceId = resolvedWorkspaceId
        ? stateRef.current.worktrees.find(
            (wt) => wt.workspaceId === resolvedWorkspaceId || worktreeIdentity(wt)?.wsId === resolvedWorkspaceId,
          )
        : undefined;

      const matchedByWorktreePath = targetWorktreePathInput
        ? stateRef.current.worktrees.find((wt) => wt.path === targetWorktreePathInput)
        : undefined;

      const activeWorktree = getActiveWorktree(stateRef.current);

      const targetWorktree = matchedByWorkspaceId ?? matchedByWorktreePath ?? activeWorktree;
      const targetWorktreePath = targetWorktree?.path;

      const tabId = createId("tab");
      const browserTab: BrowserTab = {
        kind: "browser",
        id: tabId,
        label: browserState.title || "Browser",
        browserId: browserState.browserId,
        url: browserState.url,
        title: browserState.title,
        loading: browserState.loading,
        canGoBack: browserState.canGoBack,
        canGoForward: browserState.canGoForward,
        engine: browserState.engine,
        zoomFactor: browserState.zoomFactor,
        loadError: browserState.loadError ?? null,
        profileId: browserState.profileId,
        worktreePath: targetWorktree?.path,
      };

      dispatch({ type: "ADD_TAB_WITH_SESSION", tab: browserTab, targetWorktreePath, activate: options?.activate });
      return tabId;
    },
    [dispatch],
  );

  const duplicateBrowserTab = useCallback(
    async (tabId: string, profileId?: string) => {
      const source = stateRef.current.layout.tabs.find((tab) => tab.id === tabId);
      if (!source || source.kind !== "browser") return null;
      return createBrowserTab(source.url, source.label, {
        worktreePath: source.worktreePath,
        profileId: profileId ?? source.profileId,
      });
    },
    [createBrowserTab],
  );

  const navigateBrowserTabAction = useCallback(
    async (tabId: string, url: string, paneBrowserId?: string) => {
      const browserId = getBrowserIdForTab(stateRef.current.layout, tabId, paneBrowserId);
      if (!browserId) return;
      dispatch({ type: "UPDATE_BROWSER_TAB", tabId, browserId, updates: { url, loading: true } });
      try {
        await navigateBrowser(browserId, url);
      } finally {
        dispatch({ type: "UPDATE_BROWSER_TAB", tabId, browserId, updates: { loading: false } });
      }
    },
    [dispatch],
  );

  const reloadBrowserTabAction = useCallback(
    async (tabId: string, paneBrowserId?: string, options?: BrowserReloadOptions) => {
      const browserId = getBrowserIdForTab(stateRef.current.layout, tabId, paneBrowserId);
      if (!browserId) return;
      dispatch({ type: "UPDATE_BROWSER_TAB", tabId, browserId, updates: { loading: true } });
      try {
        await reloadBrowser(browserId, options);
      } finally {
        dispatch({ type: "UPDATE_BROWSER_TAB", tabId, browserId, updates: { loading: false } });
      }
    },
    [dispatch],
  );

  // The tab bar and persisted layout read the tab record, which nothing else updates when the
  // page changes on its own (a link, or a Chromium tab's own address bar). Keep url, title and
  // engine current, and let the label follow the page title until the user renames the tab.
  useEffect(() => {
    let disposed = false;
    let unlisten: (() => void) | undefined;
    void onBrowserStateChanged((payload) => {
      const current = stateRef.current;
      // Every committed page (top-level tab or split pane) extends the tab's saved back/forward
      // stack. A browser no layout knows yet has no known profile, so it is not recorded.
      const profile = browserProfileForBrowserId(current, payload.browserId);
      if (profile && payload.loading === false) {
        browserTabNavigation.record(payload.browserId, payload.url, payload.title, profile.profileId);
      }
      const tabs = [
        ...current.layout.tabs,
        ...Object.values(current.worktreeLayouts ?? {}).flatMap((layout) => layout.tabs),
      ];
      const tabId = browserTabIdForBrowserId(tabs, payload.browserId);
      const tab = tabs.find((candidate) => candidate.id === tabId);
      if (!tabId || tab?.kind !== "browser") return;
      // Engines report an empty title while a new document commits (WKWebView's title KVO fires
      // "" before the next <title> is parsed). Keeping the last real title through that gap keeps
      // the label's "follows the title" link intact, so the next real title still renames the tab.
      const title = payload.title?.trim() || tab.title || null;
      const labelFollowsTitle = tab.label === "Browser" || tab.label === (tab.title ?? "");
      const updates: Partial<BrowserTab> = {
        url: payload.url || tab.url,
        title,
        ...(payload.engine ? { engine: payload.engine } : {}),
        ...(title && labelFollowsTitle ? { label: title } : {}),
      };
      if (
        updates.url === tab.url &&
        updates.title === (tab.title ?? null) &&
        (updates.engine ?? tab.engine) === tab.engine &&
        (updates.label ?? tab.label) === tab.label
      ) {
        return;
      }
      dispatch({ type: "UPDATE_BROWSER_TAB", tabId, browserId: payload.browserId, updates });
    }).then((cleanup) => {
      if (disposed) cleanup();
      else unlisten = cleanup;
    }).catch((error: unknown) => {
      switchDebug("browser.state-listener.error", { error: String(error) });
    });
    return () => {
      disposed = true;
      unlisten?.();
    };
  }, [dispatch]);

  const openWorkspacePortInBrowser = useCallback(
    async (port: number) => {
      const url = `http://localhost:${port}`;
      return createBrowserTab(url, `Port ${port}`);
    },
    [createBrowserTab],
  );


  // Stable identities: panes and tab menus receive these, and a fresh closure per render would
  // re-render every memoized pane on each activity report.
  const resetAgentState = useCallback(async (sessionId: string) => {
    const session = stateRef.current.sessions[sessionId];
    const backendId = session?.backendSessionId || sessionId;
    await tauriIpc.resetAgentState(backendId);
    dispatch({ type: "RESET_AGENT_STATE", sessionId });
  }, [dispatch]);
  const markBackendSessionUnavailable = useCallback((
    sessionId: string,
    backendSessionId: string,
    reason: string,
    bindingKey?: string | null,
    attemptKey?: string | null,
    attemptToken?: number | null,
    outcome?: "retryable" | "blocked",
  ) => {
    // A local loss is fenced by the session's current recovery owner context. Apply it once
    // through dispatch so the hook state, its ref and the snapshot cache stay identical; a
    // snapshot-only write is overwritten by the hook's own (rejected, still running) state.
    const current = stateRef.current.sessions[sessionId];
    const local = current?.backendSessionId === backendSessionId &&
      !isPairedWorkspaceId(workspaceId) && !isRemoteWorkspaceId(workspaceId);
    dispatch({
      type: "SESSION_BACKEND_UNAVAILABLE",
      sessionId,
      backendSessionId,
      bindingKey,
      attemptKey: attemptKey ?? (local ? current.recoveryKey : undefined),
      attemptToken: attemptToken ?? (local ? current.recoveryToken : undefined),
      outcome,
      reason,
    });
    if (local) wakeLocalSessionRecovery(workspaceId, sessionId);
  }, [dispatch, workspaceId]);

  return {
    state: renderedState,
    recoveredFromHmr,
    views,
    /** The volatile slice; read it through `useWorkspaceActivity` in the component that draws it. */
    activity: activitySource,
    openTab,
    createBrowserTab,
    openFilePreviewTab,
    openRemoteDesktopTab,
    openRemoteBrowserTab,
    openMailTab,
    openBrowserPane,
    adoptBrowserSession,
    adoptBackendSession,
    duplicateBrowserTab,
    navigateBrowserTab: navigateBrowserTabAction,
    reloadBrowserTab: reloadBrowserTabAction,
    ensureTabForWorktree,
    ensureTabForNewWorktree,
    openWorkspacePortInBrowser,
    ensureSessionBackends,
    dispatchWorkspaceAction: dispatch,
    closeTab,
    closeOtherTabs,
    releaseTabsForMove,
    closeTabsToRight,
    closeTabsToLeft,
    splitPane,
    moveTabToGroup,
    moveTabToSplit,
    detachPaneToTab,
    closePane,
    killSession,
    markWorktreeDeleted,
    activateTab,
    reorderTab,
    renameTab,
    setTabPinned,
    refreshLaneLifecycles,
    reorderWorktrees,
    beginLaneLifecycle,
    cancelLaneLifecycle,
    commitLaneLifecycle,
    focusPane,
    setPaneView,
    setSessionExecutionMode,
    togglePaneExpanded,
    setPaneRatio,
    equalizePaneRun,
    setTabGroupRatio,
    equalizeTabGroupRun,
    swapPanes,
    syncWorktrees,
    restoreWorkspace,
    resetAgentState,
    resetWorktreeAgentState: async (worktreePath: string) => {
      const sessions = Object.values(stateRef.current.sessions).filter(
        (s) => sessionWorktreePath(s) === worktreePath,
      );
      const results = await Promise.allSettled(sessions.map(async (session) => {
        const backendId = session.backendSessionId || session.id;
        await tauriIpc.resetAgentState(backendId);
        dispatch({ type: "RESET_AGENT_STATE", sessionId: session.id });
      }));
      const failures = results.filter((result) => result.status === "rejected");
      if (failures.length > 0) {
        throw Object.assign(new Error(`Agent state reset failed for ${failures.length} of ${sessions.length} sessions`), {
          results: results.map((result, index) => ({ sessionId: sessions[index].id, ...result })),
        });
      }
    },
    markBackendSessionUnavailable,
    markSessionAffirmativeExit: (
      sessionId: string,
      backendSessionId: string,
      incarnation: string,
      daemonEpoch?: string | null,
      token?: number | null,
      exitCode?: number | null,
      reason?: string | null,
    ) => {
      dispatch({
        type: "SESSION_AFFIRMATIVE_EXIT",
        sessionId,
        backendSessionId,
        incarnation,
        daemonEpoch,
        token,
        exitCode,
        reason,
      });
    },
    updateSessionTitleActivity,
    /** Acknowledges one session's pane attention in whichever workspace owns it (mounted or parked). */
    markSessionActivitySeen: (sessionId: string, owner?: string) =>
      dispatchToOwner({ type: "MARK_SESSION_ACTIVITY_SEEN", sessionId }, owner),
  };
}

export type WorkspaceStructureStore = Omit<ReturnType<typeof useWorkspaceStoreCore>, "views">;
export type WorkspaceActivityFields = Pick<WorkspaceActivityViews,
  "agents" | "tabActivity" | "worktreeActivity" | "worktreeActivityByKey" | "attentionBySessionId">;

export function useWorkspaceStore(options: UseWorkspaceStoreOptions & { subscription: "structure" }): WorkspaceStructureStore;
export function useWorkspaceStore(options?: UseWorkspaceStoreOptions): WorkspaceStructureStore & WorkspaceActivityFields;
export function useWorkspaceStore(options: UseWorkspaceStoreOptions = {}): WorkspaceStructureStore | (WorkspaceStructureStore & WorkspaceActivityFields) {
  const { views, ...store } = useWorkspaceStoreCore(options);
  if (!views) return store;
  return {
    ...store,
    agents: views.agents,
    tabActivity: views.tabActivity,
    worktreeActivity: views.worktreeActivity,
    worktreeActivityByKey: views.worktreeActivityByKey,
    attentionBySessionId: views.attentionBySessionId,
  };
}

/**
 * Authoritative describe-to-exit consumer:
 * Queries routed DescribeSession for a terminal session and, only if affirmative matching exit proof
 * is established with matching incarnation, dispatches SESSION_AFFIRMATIVE_EXIT.
 * If the session is running or absent/uncertain, preserves retained ID and activity.
 */
export async function reconcileSessionFromDescribe(
  sessionId: string,
  backendSessionId: string,
  expectedIncarnation: string | null | undefined,
  dispatch: (action: WorkspaceAction) => void,
  expectedEpoch?: string | null,
  expectedToken?: number | null,
  expectedKey?: string | null,
  getCurrentSession?: () => TerminalSession | undefined,
): Promise<"exited" | "active" | "uncertain" | "conflict"> {
  // Pre-check current session state before query when accessor is provided
  if (getCurrentSession) {
    const pre = getCurrentSession();
    if (!pre) {
      return "uncertain";
    }
    if (
      pre.backendSessionId !== backendSessionId ||
      (expectedIncarnation && pre.incarnation !== expectedIncarnation) ||
      (expectedEpoch && pre.daemonEpoch !== expectedEpoch) ||
      (expectedToken !== undefined && expectedToken !== null && pre.recoveryToken !== expectedToken) ||
      (expectedKey && (!pre.recoveryKey || pre.recoveryKey !== expectedKey))
    ) {
      return "conflict";
    }
  }
  try {
    const details = await describeTerminal(backendSessionId);
    if (!details) {
      return "uncertain";
    }

    // Target response validation:
    if (details.sessionId !== backendSessionId) {
      return "uncertain";
    }

    // Paired proxy actor absence is connection loss / uncertainty (INV-4), NEVER active PTY and NEVER process death
    if (details.isPairedProxy || details.recoveryAuthority?.isPairedProxy) {
      if (details.running && details.recoveryAuthority?.status === "proxy_actor_active") {
        return "active";
      }
      return "uncertain";
    }

    if (
      expectedIncarnation &&
      details.incarnation &&
      details.incarnation !== expectedIncarnation
    ) {
      return "conflict";
    }

    const authority = details.recoveryAuthority;
    const isAffirmative = Boolean(
      authority &&
      typeof authority === "object" &&
      authority.status === "affirmative_exit"
    );

    if (isAffirmative) {
      // Affirmative exit requires proven matching incarnation context
      if (!expectedIncarnation || !details.incarnation || details.incarnation !== expectedIncarnation) {
        return "uncertain";
      }

      // Affirmative exit requires proven matching owner epoch context
      const exitEpoch = authority?.daemonEpoch ?? details.daemonEpoch ?? null;
      if (!expectedEpoch || !exitEpoch || exitEpoch !== expectedEpoch) {
        return "uncertain";
      }

      // Affirmative exit requires proven matching numeric token context
      if (expectedToken === undefined || expectedToken === null) {
        return "uncertain";
      }

      // Late rebind / replacement check post-await against current session state:
      if (getCurrentSession) {
        const current = getCurrentSession();
        if (!current) return "uncertain";
        if (
          current.backendSessionId !== backendSessionId ||
          current.incarnation !== expectedIncarnation ||
          (expectedEpoch && current.daemonEpoch !== expectedEpoch) ||
          (expectedToken !== undefined && expectedToken !== null && current.recoveryToken !== expectedToken) ||
          (expectedKey && (!current.recoveryKey || current.recoveryKey !== expectedKey))
        ) {
          return "conflict";
        }
      }

      dispatch({
        type: "SESSION_AFFIRMATIVE_EXIT",
        sessionId,
        backendSessionId,
        incarnation: details.incarnation,
        daemonEpoch: exitEpoch,
        token: expectedToken,
        key: expectedKey ?? null,
        exitCode: authority?.exitCode ?? null,
        exitReason: authority?.processExitReason ?? null,
        reason: authority?.exitReason ?? null,
      });

      // Post-await admission verification (missing session or un-admitted transition fails closed):
      if (getCurrentSession) {
        const post = getCurrentSession();
        if (!post || post.lifecycle !== "exited") {
          return "uncertain";
        }
      }
      return "exited";
    }

    // When details.running is false without affirmative matching proof:
    if (!details.running) {
      return "uncertain";
    }

    // If running, verify identity proof if expected:
    if (expectedIncarnation && !details.incarnation) {
      return "uncertain";
    }

    return "active";
  } catch {
    return "uncertain";
  }
}

export function selectAgents(state: WorkspaceState): ActiveAgent[] {
  const allTabs = getAllTabs(state);
  const worktreesByPath = new Map<string, Worktree>();
  for (const worktree of state.worktrees) worktreesByPath.set(worktree.path, worktree);
  return allTabs.flatMap((tab) => {
    if (!isTerminalTab(tab)) return [];
    const session = state.sessions[tab.sessionId];
    if (!session) return [];
    const worktreePath = sessionWorktreePath(session);
    const worktree = worktreesByPath.get(worktreePath);
    const activity = state.activityBySessionId?.[session.id];
    const parsed = activity ? parseAgentTitle(activity.title) : null;
    return [
      {
        id: session.backendSessionId ?? session.id,
        name: parsed?.isAgent ? parsed.name : tab.label,
        task: parsed?.isAgent
          ? parsed.task
          : worktree?.branch?.replace(/^refs\/heads\//, "") ?? worktreePath,
        state: activity
          ? activityStateToAgentState(activity.state)
          // No activity entry means nothing has ever observed this pane doing agent work: a live
          // PTY alone is a shell prompt as often as it is a running agent, and claiming "working"
          // here spins the worktree row forever. Report the pane as merely alive instead.
          : session.lifecycle === "running" || session.lifecycle === "working"
            ? "starting"
            : session.lifecycle,
        worktree: session.worktree,
        worktreePath,
        sessionId: session.backendSessionId ?? session.id,
      },
    ];
  });
}

/** A pane's local activity with the daemon's judgment for its backend session laid over it. */
export function selectSessionActivity(
  state: WorkspaceState,
  sessionId: string,
  attentionBySessionId: AttentionBySessionId = {},
): TerminalActivity | undefined {
  const backendSessionId = state.sessions[sessionId]?.backendSessionId;
  return withAttention(
    state.activityBySessionId?.[sessionId],
    // The daemon reports a paired session by its owner's id; its pane holds a proxy id.
    backendSessionId
      ? workspaceSessionAttention(attentionBySessionId, state.workspaceId ?? state.sessions[sessionId]?.workspaceId,
        owningBackendSessionId(sessionId, backendSessionId))
      : undefined,
  );
}

/**
 * Every pane's activity with the daemon's attention laid over it, as the pane frames and tab dots
 * draw it. Laying attention over an entry builds a new object, so an entry whose content did not
 * change keeps the object `previous` held: a report for one pane then leaves every sibling's
 * activity prop identical and their memoized pane subtrees skip the render.
 */
export function selectPaneActivityBySessionId(
  state: WorkspaceState,
  attentionBySessionId: AttentionBySessionId,
  previous: Readonly<Record<string, TerminalActivity>> | undefined,
  precomputedAttentionByBackendId?: ReadonlyMap<string, AttentionItem>,
): Record<string, TerminalActivity> | undefined {
  const attentionSnapshot = getAttentionSnapshot();
  const hasRustAttention = attentionSnapshot.revision > 0 || attentionSnapshot.items.length > 0;
  if (Object.keys(attentionBySessionId).length === 0 && !hasRustAttention) {
    return state.activityBySessionId;
  }
  const baseBySessionId: Record<string, TerminalActivity> = {};
  for (const sessionId of Object.keys(state.sessions)) {
    const activity = selectSessionActivity(state, sessionId, attentionBySessionId);
    if (activity) baseBySessionId[sessionId] = activity;
  }
  const overlaid = hasRustAttention
    ? overlayAttentionOnPaneActivity(attentionSnapshot, state.sessions, baseBySessionId, precomputedAttentionByBackendId)
    : baseBySessionId;
  const next: Record<string, TerminalActivity> = {};
  for (const [sessionId, activity] of Object.entries(overlaid)) {
    const kept = previous?.[sessionId];
    next[sessionId] = kept && sameFields(kept, activity, "attention") ? kept : activity;
  }
  return next;
}

/** Shallow field equality; `nested` is compared one level deeper (a value rebuilt per read). */
function sameFields<T extends object>(a: T, b: T, nested?: keyof T): boolean {
  if (a === b) return true;
  const keys = Object.keys(a) as Array<keyof T>;
  if (keys.length !== Object.keys(b).length) return false;
  return keys.every((key) => {
    if (Object.is(a[key], b[key])) return true;
    const left = a[key];
    const right = b[key];
    return key === nested && typeof left === "object" && left !== null && typeof right === "object" && right !== null
      && sameFields(left as object, right as object);
  });
}

export function selectTabActivitySummaries(
  state: WorkspaceState,
  attentionBySessionId: AttentionBySessionId = {},
  precomputedAttentionByBackendId?: ReadonlyMap<string, AttentionItem>,
): Record<string, ActivitySummary> {
  const result: Record<string, ActivitySummary> = {};
  const tabSessionIdsIndex = getTabSessionIdsIndex(state);

  for (const [tabId, sessionIds] of tabSessionIdsIndex) {
    if (sessionIds.length === 0) continue;
    const activities: TerminalActivity[] = [];
    for (const sessionId of sessionIds) {
      const activity = selectSessionActivity(state, sessionId, attentionBySessionId);
      if (activity) activities.push(activity);
    }
    result[tabId] = summarizeActivities(activities, false);
  }

  const attentionSnapshot = getAttentionSnapshot();
  if (attentionSnapshot.revision > 0 || attentionSnapshot.items.length > 0) {
    return overlayAttentionOnTabSummaries(
      attentionSnapshot,
      state.layout,
      state.sessions,
      result,
      state.worktreeLayouts,
      precomputedAttentionByBackendId,
    ) as Record<string, ActivitySummary>;
  }
  return result;
}

type SessionIdsByWorktreeCacheEntry = {
  readonly worktreeLayouts: WorkspaceState["worktreeLayouts"];
  readonly sessions: WorkspaceState["sessions"];
  readonly byWorktree: Map<string, readonly string[]>;
};

const sessionIdsByWorktreeCache = new WeakMap<LayoutState, SessionIdsByWorktreeCacheEntry>();

function getSessionIdsByWorktree(state: WorkspaceState): Map<string, readonly string[]> {
  const cached = sessionIdsByWorktreeCache.get(state.layout);
  if (
    cached &&
    cached.worktreeLayouts === state.worktreeLayouts &&
    cached.sessions === state.sessions
  ) {
    return cached.byWorktree;
  }
  const sets = new Map<string, Set<string>>();
  const tabSessionIdsIndex = getTabSessionIdsIndex(state);
  for (const sessionIds of tabSessionIdsIndex.values()) {
    if (sessionIds.length === 0) continue;
    for (const sessionId of sessionIds) {
      const session = state.sessions[sessionId];
      if (!session) continue;
      const worktreePath = canonicalWorktreeKey(sessionWorktreePath(session));
      let bucket = sets.get(worktreePath);
      if (!bucket) {
        bucket = new Set<string>();
        sets.set(worktreePath, bucket);
      }
      bucket.add(sessionId);
    }
  }
  const byWorktree = new Map<string, readonly string[]>();
  for (const [key, bucket] of sets) {
    byWorktree.set(key, [...bucket]);
  }
  sessionIdsByWorktreeCache.set(state.layout, {
    worktreeLayouts: state.worktreeLayouts,
    sessions: state.sessions,
    byWorktree,
  });
  return byWorktree;
}

export function selectWorktreeActivitySummaries(
  state: WorkspaceState,
  attentionBySessionId: AttentionBySessionId = {},
  precomputedAttentionByBackendId?: ReadonlyMap<string, AttentionItem>,
): Record<string, ActivitySummary> {
  const result: Record<string, ActivitySummary> = {};
  const sessionIdsByWorktree = getSessionIdsByWorktree(state);

  for (const worktree of state.worktrees) {
    const key = canonicalWorktreeKey(worktree.path);
    const sessionIds = sessionIdsByWorktree.get(key);
    if (!sessionIds || sessionIds.length === 0) {
      result[worktree.path] = summarizeActivities([], false);
      continue;
    }
    const activities: TerminalActivity[] = [];
    for (const sessionId of sessionIds) {
      const activity = selectSessionActivity(state, sessionId, attentionBySessionId);
      if (activity) activities.push(activity);
    }
    result[worktree.path] = summarizeActivities(activities, false);
  }

  const attentionSnapshot = getAttentionSnapshot();
  if (attentionSnapshot.revision > 0 || attentionSnapshot.items.length > 0) {
    return overlayAttentionOnWorktreeSummaries(
      attentionSnapshot,
      state.worktrees,
      state.sessions,
      result,
      precomputedAttentionByBackendId,
    ) as Record<string, ActivitySummary>;
  }
  return result;
}

/**
 * Worktree activity for every project EXCEPT the mounted one.
 *
 * The store is per project: `useWorkspaceStore({ workspaceId })` mounts one workspace at a time, so
 * an agent running in another project has no live store to feed the sidebar. Its rows would sit
 * blank while the agent works, then light up again the moment the user switched back. The snapshot
 * cache already holds each workspace's last state, which is what the sidebar reads here.
 *
 * The mounted workspace is excluded on purpose: its snapshot lags the live reducer state by a
 * render, and the caller merges this map UNDER the live one.
 */
export function selectWorktreeActivitySummariesAcrossWorkspaces(
  mountedWorkspaceId: string,
  attentionBySessionId: AttentionBySessionId = {},
): Record<string, ActivitySummary> {
  const merged: Record<string, ActivitySummary> = {};
  const attentionSnapshot = getAttentionSnapshot();
  const ownersVersion = pairedSessionOwnersVersion();
  const attentionByBackendId = selectAttentionByBackendSessionId(attentionSnapshot);

  for (const [workspaceId, snapshot] of listWorkspaceSnapshots()) {
    if (workspaceId === mountedWorkspaceId) continue;
    const summary = getCachedParkedWorkspaceSummaries(
      workspaceId,
      snapshot,
      attentionBySessionId,
      attentionSnapshot,
      ownersVersion,
      attentionByBackendId,
    );
    Object.assign(merged, summary.unscoped);
  }

  return merged;
}

/** Workspace-scoped activity summaries keyed by `worktreeActivityKey(workspaceId, path)`. */
export function selectScopedWorktreeActivitySummaries(
  state: WorkspaceState,
  attentionBySessionId: AttentionBySessionId = {},
  fallbackWorkspaceId?: string,
  precomputedAttentionByBackendId?: ReadonlyMap<string, AttentionItem>,
): Record<string, ActivitySummary> {
  const ownerId = state.workspaceId ?? fallbackWorkspaceId;
  if (!ownerId) return {};
  const byPath = selectWorktreeActivitySummaries(
    state.workspaceId === ownerId ? state : { ...state, workspaceId: ownerId },
    attentionBySessionId,
    precomputedAttentionByBackendId,
  );
  const scoped: Record<string, ActivitySummary> = {};
  for (const [path, summary] of Object.entries(byPath)) {
    scoped[worktreeActivityKey(ownerId, path)] = summary;
  }
  return scoped;
}

/** Workspace-scoped activity summaries for every parked workspace snapshot (no path collisions). */
export function selectScopedWorktreeActivitySummariesAcrossWorkspaces(
  mountedWorkspaceId: string,
  attentionBySessionId: AttentionBySessionId = {},
): Record<string, ActivitySummary> {
  const merged: Record<string, ActivitySummary> = {};
  const attentionSnapshot = getAttentionSnapshot();
  const ownersVersion = pairedSessionOwnersVersion();
  const attentionByBackendId = selectAttentionByBackendSessionId(attentionSnapshot);
  for (const [workspaceId, snapshot] of listWorkspaceSnapshots()) {
    if (workspaceId === mountedWorkspaceId) continue;
    const summary = getCachedParkedWorkspaceSummaries(
      workspaceId,
      snapshot,
      attentionBySessionId,
      attentionSnapshot,
      ownersVersion,
      attentionByBackendId,
    );
    Object.assign(merged, summary.scoped);
  }
  return merged;
}

const workspaceHostIdMapCache = new WeakMap<readonly RegisteredProject[], Map<string, string>>();

function getWorkspaceHostIdMap(projects: readonly RegisteredProject[]): Map<string, string> {
  let map = workspaceHostIdMapCache.get(projects);
  if (map) return map;
  map = new Map<string, string>();
  for (const project of projects) {
    if (map.has(project.workspaceId)) continue;
    const target = project.target;
    if (target && target.kind !== "local") {
      map.set(project.workspaceId, target.hostId);
    } else if (isPairedWorkspaceId(project.workspaceId)) {
      map.set(project.workspaceId, project.workspaceId.slice("daemon:".length));
    } else if (isRemoteWorkspaceId(project.workspaceId)) {
      map.set(project.workspaceId, project.workspaceId.slice("ssh:".length));
    } else {
      map.set(project.workspaceId, LOCAL_HOST_ID);
    }
  }
  workspaceHostIdMapCache.set(projects, map);
  return map;
}

function resolveWorkspaceHostId(workspaceId: string, hostIdMap?: ReadonlyMap<string, string>): string {
  const mapped = hostIdMap?.get(workspaceId);
  if (mapped !== undefined) return mapped;
  if (isPairedWorkspaceId(workspaceId)) return workspaceId.slice("daemon:".length);
  if (isRemoteWorkspaceId(workspaceId)) return workspaceId.slice("ssh:".length);
  return LOCAL_HOST_ID;
}

/** Backend bindings are host-scoped: backend ids may repeat on different machines. */
function workspaceHostId(workspaceId: string, projects: readonly RegisteredProject[] = []): string {
  if (projects.length > 0) {
    return resolveWorkspaceHostId(workspaceId, getWorkspaceHostIdMap(projects));
  }
  return resolveWorkspaceHostId(workspaceId);
}

const scopedAttentionMaps = new WeakMap<AttentionBySessionId, boolean>();

/** Attention maps are immutable once built, so whether one is scoped is computed once per map. */
function isScopedAttentionMap(entries: AttentionBySessionId): boolean {
  let scoped = scopedAttentionMaps.get(entries);
  if (scoped === undefined) {
    scoped = Object.keys(entries).some((key) => key.includes("\0"));
    scopedAttentionMaps.set(entries, scoped);
  }
  return scoped;
}

function workspaceSessionAttention(entries: AttentionBySessionId, workspaceId: string | undefined, backendId: string) {
  const scoped = entries[`${workspaceId}\0${backendId}`] ?? entries[`${workspaceHostId(workspaceId ?? "default")}\0${backendId}`];
  // Legacy callers supply only backend ids. A scoped map must never fall back across hosts.
  return scoped ?? (isScopedAttentionMap(entries) ? undefined : entries[backendId]);
}

/** Add live sessions with no mounted or parked tab to both sidebar activity projections. */
export function mergeUnmountedDaemonWorktreeActivities({
  mountedSummaries, scopedSummaries, daemonSessions, registeredProjects, inactiveProjectWorktrees, boundBackendKeys,
  extraBoundBackendKeys, attentionByBackendId: precomputedAttentionByBackendId,
}: {
  mountedSummaries: Readonly<Record<string, ActivitySummary>>;
  scopedSummaries: Readonly<Record<string, ActivitySummary>>;
  daemonSessions: readonly FleetSession[];
  registeredProjects: readonly RegisteredProject[];
  inactiveProjectWorktrees: Readonly<Record<string, readonly Worktree[]>>;
  boundBackendKeys: ReadonlySet<string>;
  extraBoundBackendKeys?: ReadonlySet<string>;
  attentionByBackendId?: ReadonlyMap<string, AttentionItem>;
}): { worktreeActivity: Record<string, ActivitySummary>; worktreeActivityByKey: Record<string, ActivitySummary> } {
  const worktreeActivity = { ...mountedSummaries };
  const worktreeActivityByKey = { ...scopedSummaries };
  if (daemonSessions.length === 0) {
    return { worktreeActivity, worktreeActivityByKey };
  }
  const projected = new Set<string>();
  const attentionSnapshot = getAttentionSnapshot();
  const attentionByBackendId = precomputedAttentionByBackendId ?? selectAttentionByBackendSessionId(attentionSnapshot);
  const hostIdMap = getWorkspaceHostIdMap(registeredProjects);
  const candidatesByHostAndCwd = new Map<string, Array<{ readonly project: RegisteredProject; readonly path: string }>>();
  for (const project of registeredProjects) {
    const hostId = resolveWorkspaceHostId(project.workspaceId, hostIdMap);
    const seenCwds = new Set<string>();
    const inactive = inactiveProjectWorktrees[project.workspaceId];
    if (inactive) {
      for (const worktree of inactive) {
        const cwd = canonicalWorktreeKey(worktree.path);
        if (seenCwds.has(cwd)) continue;
        seenCwds.add(cwd);
        const lookupKey = `${hostId}\0${cwd}`;
        let list = candidatesByHostAndCwd.get(lookupKey);
        if (!list) {
          list = [];
          candidatesByHostAndCwd.set(lookupKey, list);
        }
        list.push({ project, path: worktree.path });
      }
    }
    const repoCwd = canonicalWorktreeKey(project.repoRoot);
    if (!seenCwds.has(repoCwd)) {
      const lookupKey = `${hostId}\0${repoCwd}`;
      let list = candidatesByHostAndCwd.get(lookupKey);
      if (!list) {
        list = [];
        candidatesByHostAndCwd.set(lookupKey, list);
      }
      list.push({ project, path: project.repoRoot });
    }
  }
  for (const session of daemonSessions) {
    const backendId = backendSessionIdOf(session.sessionRef);
    const binding = `${session.hostId}\0${backendId}`;
    if (boundBackendKeys.has(binding) || extraBoundBackendKeys?.has(binding) || projected.has(binding)) continue;
    const group = effectiveSessionAttentionGroup(session);
    if (group === "seen" && !attentionByBackendId.has(backendId)) continue;
    const candidates = candidatesByHostAndCwd.get(`${session.hostId}\0${canonicalWorktreeKey(session.cwd)}`);
    if (!candidates) continue;
    const match = candidates.find(
      ({ project }) =>
        !session.workspaceId ||
        session.workspaceId === project.workspaceId ||
        session.workspaceId === project.remoteWorkspaceId,
    );
    if (!match) continue;
    const { project, path } = match;
    const stale = isPairedSessionStale(session);
    const activity: TerminalActivity = {
      state: activityStateForGroup(group, "done"), title: session.title, isAgent: true,
      agentType: session.agent, seen: false,
      ...(session.outcome ? { outcome: session.outcome } : {}),
      ...(session.health?.type === "failed" ? { failed: true } : {}),
      ...(session.pendingPrompt ? { kind: session.pendingPrompt.kind === "question" ? "question" : "permission" } as const : {}),
      ...(stale ? { attention: { group, stale } } : {}),
    };
    // summarizeActivities draws a live claim from a host the watcher can't reach as stale, never
    // as running or needs input; an unseen completion stays a completion.
    const summary = overlayAttentionOnUnmountedSession(attentionSnapshot, attentionByBackendId, backendId,
      group === "seen" ? undefined : summarizeActivities([activity], group === "unread" || (group === "needsYou" && !stale)));
    if (!summary) continue;
    const key = worktreeActivityKey(project.workspaceId, path);
    worktreeActivity[path] = combineActivitySummaries([...(worktreeActivity[path] ? [worktreeActivity[path]] : []), summary]);
    worktreeActivityByKey[key] = combineActivitySummaries([...(worktreeActivityByKey[key] ? [worktreeActivityByKey[key]] : []), summary]);
    projected.add(binding);
  }
  return { worktreeActivity, worktreeActivityByKey };
}

/** The activity word a notification names for a daemon group. */
function activityStateForGroup(group: AttentionGroup, fallback: TerminalActivityState): TerminalActivityState {
  if (group === "needsYou") return "waiting";
  if (group === "unread") return "done";
  if (group === "working") return "working";
  return fallback;
}

let notificationWorkspaceLabelCache: {
  source: readonly RegisteredProject[];
  sshHosts: ReturnType<typeof getCachedSshHosts>;
  labelsByWorkspaceId: Map<string, string>;
} | null = null;

/** Match ProjectHeader labels without tying parked-workspace events to the active project. */
export function selectNotificationWorkspaceLabel(state: WorkspaceState): string | undefined {
  const workspaceId = state.workspaceId;
  if (!workspaceId) return undefined;
  // The shown list first (it carries account-document projects), else this machine's own list;
  // either is the same array until it changes, so it keys the cache.
  const source = listedProjects();
  const sshHosts = getCachedSshHosts();
  if (
    notificationWorkspaceLabelCache
    && notificationWorkspaceLabelCache.source === source
    && notificationWorkspaceLabelCache.sshHosts === sshHosts
  ) {
    return notificationWorkspaceLabelCache.labelsByWorkspaceId.get(workspaceId) ?? workspaceId;
  }
  const projects = source.filter((project) =>
    typeof project.workspaceId === "string" && typeof project.repoRoot === "string" && hasValidProjectTarget(project));
  const labelsByWorkspaceId = new Map<string, string>();
  const hasSshProject = projects.some((candidate) => candidate.target?.kind === "ssh");
  if (hasSshProject) {
    const groups = groupProjects(projects);
    const groupSizeByWorkspaceId = new Map<string, number>();
    for (const group of groups) {
      const size = group.memberProjects.length;
      for (const member of group.memberProjects) {
        groupSizeByWorkspaceId.set(member.workspaceId, size);
      }
    }
    const sshHostLabelById = new Map<string, string>();
    for (const host of sshHosts ?? []) {
      if (host.label) sshHostLabelById.set(host.id, host.label);
    }
    for (const project of projects) {
      const remote = project.target?.kind === "ssh" ? project.target : null;
      if (!remote) continue;
      const folderName = repoFolderName(project.repoRoot) ?? "/";
      const hostLabel = sshHostLabelById.get(remote.hostId) ?? project.hostLabel ?? remote.hostId;
      const standalone = groupSizeByWorkspaceId.get(project.workspaceId) === 1;
      labelsByWorkspaceId.set(project.workspaceId, standalone && hostLabel ? `${folderName} (${hostLabel})` : folderName);
    }
  }
  notificationWorkspaceLabelCache = { source, sshHosts, labelsByWorkspaceId };
  return labelsByWorkspaceId.get(workspaceId) ?? workspaceId;
}

function initWorkspaceState({
  workspaceId,
  initialWorktrees,
}: {
  workspaceId: string;
  initialWorktrees: Worktree[];
}): { state: WorkspaceState; recoveredFromHmr: boolean } {
  const hmrState = getHmrWorkspaceState(workspaceId);
  if (hmrState) {
    switchDebug("workspace.state.init", {
      workspaceId,
      source: "hmr",
      worktreeCount: hmrState.worktrees.length,
      tabCount: hmrState.layout.tabs.length,
      sessionCount: Object.keys(hmrState.sessions).length,
    });
    return { state: { ...hmrState, workspaceId }, recoveredFromHmr: true };
  }
  const snapshot = getWorkspaceSnapshot(workspaceId);
  if (snapshot) {
    switchDebug("workspace.state.init", {
      workspaceId,
      source: "snapshot",
      worktreeCount: snapshot.worktrees.length,
      tabCount: snapshot.layout.tabs.length,
      sessionCount: Object.keys(snapshot.sessions).length,
    });
    return { state: { ...snapshot, workspaceId }, recoveredFromHmr: false };
  }
  switchDebug("workspace.state.init", {
    workspaceId,
    source: "empty",
    initialWorktreeCount: initialWorktrees.length,
  });
  return { state: createInitialState(initialWorktrees, workspaceId), recoveredFromHmr: false };
}

export function createInitialState(worktrees: Worktree[], workspaceId?: string): WorkspaceState {
  return {
    workspaceId,
    worktrees,
    activeWorktreePath: worktrees[0]?.path ?? null,
    sessions: {},
    layout: createLayoutState(),
    worktreeLayouts: {},
    activityBySessionId: {},
  };
}

export function workspaceReducer(state: WorkspaceState, action: WorkspaceAction): WorkspaceState {
  if (action.type === "LOCAL_RECOVERY_ATTEMPT") {
    const session = state.sessions[action.sessionId];
    if (!session) return state;
    return { ...state, sessions: { ...state.sessions, [action.sessionId]: {
      ...session, recoveryKey: action.key, recoveryToken: action.token,
    } } };
  }
  if (action.type === "LOCAL_SPLIT_UPDATE") {
    const current = state.sessions[action.session.id];
    if (!current) return state;
    const currentIntent = localSplitIntent(current);
    const incomingIntent = localSplitIntent(action.session);
    if (currentIntent && (!incomingIntent || incomingIntent.requestId !== currentIntent.requestId ||
      incomingIntent.generation < currentIntent.generation)) return state;
    return { ...state, sessions: { ...state.sessions, [action.session.id]: action.session } };
  }
  if (action.type === "LOCAL_SPLIT_REMOVE") {
    const sessions = { ...state.sessions };
    delete sessions[action.sessionId];
    const located = locateSessionAcrossLayouts(state, action.sessionId);
    if (!located || !located.leafId) {
      return { ...state, sessions };
    }
    const { worktreePath, tabId, leafId } = located;
    const targetLayout = worktreePath === null ? state.layout : state.worktreeLayouts?.[worktreePath];
    if (!targetLayout) {
      return { ...state, sessions };
    }
    const tabLayout = targetLayout.layoutsByTabId?.[tabId];
    if (!tabLayout || tabLayout.root.type === "leaf") {
      return { ...state, sessions };
    }
    let updatedLayout = layoutReducer(targetLayout, { type: "CLOSE_PANE", tabId, leafId });
    if (updatedLayout === targetLayout) {
      return { ...state, sessions };
    }
    const tab = targetLayout.tabs.find((candidate) => candidate.id === tabId);
    if (tab && isTerminalTab(tab) && action.sessionId === tab.sessionId) {
      const remainingLayout = updatedLayout.layoutsByTabId[tabId];
      const replacementSessionId = Object.values(remainingLayout?.sessionIdsByLeafId ?? {}).find(Boolean);
      if (replacementSessionId && replacementSessionId !== tab.sessionId) {
        updatedLayout = {
          ...updatedLayout,
          tabs: updatedLayout.tabs.map((candidate) =>
            candidate.id === tabId && isTerminalTab(candidate)
              ? { ...candidate, sessionId: replacementSessionId }
              : candidate,
          ),
        };
      }
    }
    if (worktreePath === null) {
      return { ...state, sessions, layout: updatedLayout };
    } else {
      return {
        ...state,
        sessions,
        worktreeLayouts: {
          ...state.worktreeLayouts,
          [worktreePath]: updatedLayout,
        },
      };
    }
  }
  switch (action.type) {
    case "RESTORE_WORKSPACE": {
      // Lane lifecycle, server order, owners, key format, pending undos and the durable reorder
      // outbox are app-global across projects; a project switch or disk/layout restore must never
      // wipe or roll them back to an empty or parked workspace snapshot, nor resurrect cleared
      // app-global flags (`laneHolderUnreachable`, `laneArchivedRevisions`, `laneOwners`).
      const {
        laneLifecycle: incomingLaneLifecycle,
        laneRevisions: incomingLaneRevisions,
        laneArchivedRevisions: incomingLaneArchivedRevisions,
        laneModelRevision: incomingLaneModelRevision,
        lanePullRequests: incomingLanePullRequests,
        lanePinnedTabs: incomingLanePinnedTabs,
        laneOrder: incomingLaneOrder,
        laneOrderOutbox: incomingLaneOrderOutbox,
        localWorktreeOrder: incomingLocalWorktreeOrder,
        laneKeyFormat: incomingLaneKeyFormat,
        laneOwners: incomingLaneOwners,
        laneHolderUnreachable: incomingLaneHolderUnreachable,
        lanePending: incomingLanePending,
        ...restoredWorkspace
      } = action.state;
      const hasLiveLaneState =
        state.laneLifecycle !== undefined ||
        state.laneOrder !== undefined ||
        state.laneKeyFormat !== undefined ||
        state.laneRevisions !== undefined ||
        state.laneModelRevision !== undefined;
      const keep = <K extends keyof WorkspaceState>(key: K, incoming: WorkspaceState[K], strictWhenLive = false) => {
        if (state[key] !== undefined) return { [key]: state[key] };
        if (strictWhenLive && hasLiveLaneState) return {};
        return incoming !== undefined ? { [key]: incoming } : {};
      };
      return {
        ...restoredWorkspace,
        sessions: { ...restoredWorkspace.sessions, ...Object.fromEntries(
          Object.entries(state.sessions).filter(([id, current]) => {
            const incoming = restoredWorkspace.sessions[id];
            return incoming && current.backendSessionId && (
              incoming.backendSessionId !== current.backendSessionId ||
              incoming.incarnation !== current.incarnation ||
              (localSplitIntent(incoming)?.generation ?? 0) < (localSplitIntent(current)?.generation ?? 0)
            );
          }),
        ) },
        workspaceId: restoredWorkspace.workspaceId ?? state.workspaceId,
        worktreeLayouts: restoredWorkspace.worktreeLayouts ?? {},
        activityBySessionId: restoredWorkspace.activityBySessionId ?? {},
        ...keep("laneLifecycle", incomingLaneLifecycle),
        ...keep("laneRevisions", incomingLaneRevisions),
        ...keep("laneArchivedRevisions", incomingLaneArchivedRevisions, true),
        ...keep("laneModelRevision", incomingLaneModelRevision),
        ...keep("lanePullRequests", incomingLanePullRequests),
        ...keep("lanePinnedTabs", incomingLanePinnedTabs),
        ...keep("laneOrder", incomingLaneOrder),
        ...keep("laneOrderOutbox", incomingLaneOrderOutbox),
        ...keep("localWorktreeOrder", incomingLocalWorktreeOrder),
        ...keep("laneKeyFormat", incomingLaneKeyFormat),
        ...keep("laneOwners", incomingLaneOwners, true),
        ...keep("laneHolderUnreachable", incomingLaneHolderUnreachable, true),
        ...keep("lanePending", incomingLanePending),
      };
    }
    case "ADD_WORKTREES": {
      const added = new Map(action.worktrees.map((worktree) => [worktree.path, worktree] as const));
      const worktrees = state.worktrees.map((worktree) => added.get(worktree.path) ?? worktree);
      const listedPaths = new Set(worktrees.map((worktree) => worktree.path));
      worktrees.push(...[...added.values()].filter((worktree) => !listedPaths.has(worktree.path)));
      const activeKey = canonicalWorktreeKey(state.activeWorktreePath ?? "");
      const activePath = worktrees[0]?.path;
      if (!activePath || state.layout.tabs.length > 0 ||
          worktrees.some((worktree) => canonicalWorktreeKey(worktree.path) === activeKey)) {
        return { ...state, worktrees };
      }
      const worktreeLayouts = { ...(state.worktreeLayouts ?? {}) };
      const parked = findWorktreeLayoutEntry(worktreeLayouts, activePath);
      if (parked) delete worktreeLayouts[parked[0]];
      return { ...state, worktrees, activeWorktreePath: activePath, layout: parked?.[1] ?? createLayoutState(), worktreeLayouts };
    }
    case "SET_WORKTREES": {
      const validWorktreePaths = new Set(action.worktrees.map((worktree) => canonicalWorktreeKey(worktree.path)));
      const retainedSessionIds = new Set(action.retainedSessionIds ?? []);
      const isRetained = (session: TerminalSession | undefined): boolean =>
        Boolean(session && retainedSessionIds.has(session.backendSessionId ?? session.id));
      const sessions = Object.fromEntries(
        Object.entries(state.sessions).filter(
          ([, session]) =>
            validWorktreePaths.has(canonicalWorktreeKey(sessionWorktreePath(session))) || isRetained(session),
        ),
      );
      const activityBySessionId = Object.fromEntries(
        Object.entries(state.activityBySessionId ?? {}).filter(([sessionId]) => Boolean(sessions[sessionId])),
      );
      let layout = state.layout;
      for (const tab of [...state.layout.tabs]) {
        layout = pruneTabWithoutSessions(layout, tab, (sessionId) => Boolean(sessions[sessionId]));
        const hasRetainedSession = [...getTabSessionIdsForLayout(layout, tab.id)].some((sessionId) => Boolean(sessions[sessionId]));
        if (isTerminalTab(tab) && !hasRetainedSession) {
          layout = layoutReducer(layout, { type: "CLOSE_TAB", tabId: tab.id });
        }
      }
      const worktreeLayouts: Record<string, LayoutState> = {};
      for (const [path, parkedLayout] of Object.entries(state.worktreeLayouts ?? {})) {
        // A parked layout normally disappears with its worktree, but a tab whose PTY is still
        // running must not be destroyed: keep the layout so the session stays reachable.
        const keepsRetainedTab = [...parkedLayout.tabs].some((tab) =>
          [...getTabSessionIdsForLayout(parkedLayout, tab.id)].some((sessionId) => isRetained(sessions[sessionId])),
        );
        if (!validWorktreePaths.has(canonicalWorktreeKey(path)) && !keepsRetainedTab) continue;
        let cleanedLayout = parkedLayout;
        for (const tab of [...parkedLayout.tabs]) {
          cleanedLayout = pruneTabWithoutSessions(cleanedLayout, tab, (sessionId) => Boolean(sessions[sessionId]));
          const hasRetainedSession = [...getTabSessionIdsForLayout(cleanedLayout, tab.id)].some((sessionId) => Boolean(sessions[sessionId]));
          if (isTerminalTab(tab) && !hasRetainedSession) {
            cleanedLayout = layoutReducer(cleanedLayout, { type: "CLOSE_TAB", tabId: tab.id });
          }
        }
        worktreeLayouts[path] = cleanedLayout;
      }
      let activeWorktreePath = state.activeWorktreePath;
      if (!activeWorktreePath || !validWorktreePaths.has(canonicalWorktreeKey(activeWorktreePath))) {
        // The active row left the listing while its PTYs kept running, so its tabs are still on
        // screen. Moving the active row somewhere else while leaving those tabs visible desyncs the
        // two, and the next click then parks them under a worktree that does not own them - which
        // is how a live pane becomes unreachable. The listing wins only when nothing live is shown.
        const keepsVisibleLiveTab = [...layout.tabs].some((tab) =>
          [...getTabSessionIdsForLayout(layout, tab.id)].some((sessionId) => isRetained(sessions[sessionId])),
        );
        if (!keepsVisibleLiveTab) {
          activeWorktreePath = action.worktrees[0]?.path ?? null;
          const fallback = activeWorktreePath ? findWorktreeLayoutEntry(worktreeLayouts, activeWorktreePath) : undefined;
          layout = fallback?.[1] ?? createLayoutState();
          if (fallback) delete worktreeLayouts[fallback[0]];
        }
      }
      return {
        ...state,
        worktrees: action.held?.length ? [...action.worktrees, ...action.held] : action.worktrees,
        activeWorktreePath,
        sessions,
        layout,
        worktreeLayouts,
        activityBySessionId,
      };
    }
    case "UPDATE_BROWSER_TAB": {
      const updateLayout = (layout: LayoutState): LayoutState => {
        const browserId = getBrowserIdForTab(layout, action.tabId, action.browserId);
        if (!browserId) return layout;
        const tabs = layout.tabs.map((tab) =>
          tab.id === action.tabId && tab.kind === "browser" && tab.browserId === browserId
            ? { ...tab, ...action.updates }
            : tab,
        );
        const tabLayout = layout.layoutsByTabId[action.tabId];
        if (!tabLayout?.contentsByLeafId) return { ...layout, tabs };
        const contentsByLeafId = { ...tabLayout.contentsByLeafId };
        for (const [leafId, content] of Object.entries(contentsByLeafId)) {
          if (content.kind === "browser" && (content.browser?.browserId ?? content.browserId) === browserId) {
            const { kind: _kind, browser, ...legacyBrowser } = content;
            contentsByLeafId[leafId] = createBrowserPaneContent({
              ...legacyBrowser,
              ...browser,
              browserId,
              url: browser?.url ?? content.url ?? "about:blank",
              ...action.updates,
            });
          }
        }
        return {
          ...layout,
          tabs,
          layoutsByTabId: {
            ...layout.layoutsByTabId,
            [action.tabId]: { ...tabLayout, contentsByLeafId },
          },
        };
      };
      const layout = updateLayout(state.layout);
      if (layout !== state.layout) return { ...state, layout };
      const worktreeLayouts = { ...(state.worktreeLayouts ?? {}) };
      for (const [wtPath, parkedLayout] of Object.entries(worktreeLayouts)) {
        worktreeLayouts[wtPath] = updateLayout(parkedLayout);
      }
      return { ...state, worktreeLayouts };
    }
    case "SELECT_WORKTREE": {
      const selectedWorktree = state.worktrees.find((worktree) => canonicalWorktreeKey(worktree.path) === canonicalWorktreeKey(action.path));
      if (!selectedWorktree) return state;
      // The layout on screen belongs to the active worktree, or - when the listing dropped that row
      // while its PTYs kept running - to whichever worktree its tabs actually point at. Both are the
      // same worktree as far as this switch is concerned, and neither may be replaced by an empty
      // layout: clicking the worktree whose panes are already on screen must keep them.
      const ownerPath =
        state.activeWorktreePath ??
        state.layout.tabs
          .map((tab) => getTabWorktreePath(state, tab.id))
          .find((path): path is string => Boolean(path)) ??
        null;
      if (ownerPath && canonicalWorktreeKey(selectedWorktree.path) === canonicalWorktreeKey(ownerPath)) {
        const selected = state.activeWorktreePath ? state : { ...state, activeWorktreePath: selectedWorktree.path };
        return selected.layout.activeTabId
          ? workspaceReducer(selected, { type: "ACTIVATE_TAB", tabId: selected.layout.activeTabId })
          : selected;
      }

      // The outgoing layout is parked, never dropped: selecting the previous worktree again brings
      // its tabs back, and the target starts from its own parked layout when it has one.
      const nextWorktreeLayouts = { ...(state.worktreeLayouts ?? {}) };
      if (ownerPath) {
        const previous = findWorktreeLayoutEntry(nextWorktreeLayouts, ownerPath);
        nextWorktreeLayouts[previous?.[0] ?? ownerPath] = state.layout;
      }
      const nextEntry = findWorktreeLayoutEntry(nextWorktreeLayouts, selectedWorktree.path);
      const nextLayout = nextEntry?.[1] ?? createLayoutState();
      if (nextEntry) delete nextWorktreeLayouts[nextEntry[0]];

      const selected = {
        ...state,
        activeWorktreePath: selectedWorktree.path,
        layout: nextLayout,
        worktreeLayouts: nextWorktreeLayouts,
      };
      return nextLayout.activeTabId
        ? workspaceReducer(selected, { type: "ACTIVATE_TAB", tabId: nextLayout.activeTabId })
        : selected;
    }
    case "ADD_TAB_WITH_SESSION": {
      const sessions = action.session ? { ...state.sessions, [action.session.id]: action.session } : state.sessions;
      const sessionId = action.session?.id;
      const targetWorktreePath =
        action.targetWorktreePath ??
        action.session?.worktreePath ??
        (action.tab.kind === "browser" ? action.tab.worktreePath : undefined);

      if (targetWorktreePath && state.activeWorktreePath && targetWorktreePath !== state.activeWorktreePath) {
        const targetLayout = state.worktreeLayouts?.[targetWorktreePath] ?? createLayoutState();
        const updatedLayout = layoutReducer(targetLayout, { type: "ADD_TAB", tab: action.tab, sessionId, activate: action.activate, view: action.view, leafId: action.leafId });
        return {
          ...state,
          sessions,
          worktreeLayouts: {
            ...(state.worktreeLayouts ?? {}),
            [targetWorktreePath]: updatedLayout,
          },
        };
      }

      return {
        ...state,
        sessions,
        layout: layoutReducer(state.layout, { type: "ADD_TAB", tab: action.tab, sessionId, activate: action.activate, view: action.view, leafId: action.leafId }),
      };
    }
    case "REORDER_TAB":
      return { ...state, layout: layoutReducer(state.layout, action) };
    case "RENAME_TAB":
    case "SET_REMOTE_BROWSER_TITLE":
      return { ...state, layout: layoutReducer(state.layout, action) };
    case "SET_TAB_PINNED": {
      const layout = layoutReducer(state.layout, action);
      // The tab pin is the owner saying "keep this row where it is". The server's unit is the
      // worktree row, so the pin folds into that row's per-worktree pin set under the lifecycle
      // key (see `laneLifecycleKey`), which is what makes a pin survive a restart.
      const worktreePath = getTabWorktreePath(state, action.tabId);
      const row = worktreePath ? state.worktrees.find((worktree) => worktree.path === worktreePath) : undefined;
      if (!worktreePath || !row) return { ...state, layout };
      const { worktreeKey: key } = worktreeLifecycleIdentity(row, state.workspaceId, renderedLaneOwnerOf(state));
      const current = state.lanePinnedTabs?.[key] ?? [];
      const next = foldTabPin(current, action.tabId, action.pinned);
      if (next.length === current.length && next.every((tabId, index) => tabId === current[index])) {
        return { ...state, layout };
      }
      return { ...state, layout, lanePinnedTabs: { ...state.lanePinnedTabs, [key]: next } };
    }
    case "SET_LANE_LIFECYCLE_MODEL": {
      // Reject an out-of-order complete snapshot whose aggregate revision regressed (except
      // `fromReconcile`, where `converge_managed_row` may delete duplicate provisional rows).
      if (
        action.completeSnapshot &&
        !action.fromReconcile &&
        action.modelRevision !== undefined &&
        state.laneModelRevision !== undefined &&
        action.modelRevision < state.laneModelRevision
      ) {
        return state;
      }

      const rows: Record<string, LaneLifecycleState> = { ...action.rows };
      const pinnedTabs: Record<string, string[]> = { ...action.pinnedTabs };
      const pullRequests: Record<string, LanePullRequestView | null> = { ...action.pullRequests };
      const revisions: Record<string, number> = { ...action.revisions };
      const archivedRevisions: Record<string, number> = { ...(state.laneArchivedRevisions ?? {}) };

      for (const [key, archivedRev] of Object.entries(action.archivedRevisions ?? {})) {
        const prevMax = Math.max(
          state.laneRevisions?.[key] ?? -Infinity,
          state.laneArchivedRevisions?.[key] ?? -Infinity,
        );
        if (archivedRev >= prevMax) {
          archivedRevisions[key] = archivedRev;
          rows[key] = "archived";
          delete pinnedTabs[key];
          delete pullRequests[key];
          delete revisions[key];
        }
      }

      // Row-level metadata protection (isolated from section-level order freshness).
      const allPriorKeys = new Set([
        ...Object.keys(state.laneRevisions ?? {}),
        ...Object.keys(state.laneArchivedRevisions ?? {}),
      ]);
      for (const key of allPriorKeys) {
        const prevActiveRev = state.laneRevisions?.[key] ?? -Infinity;
        const prevArchivedRev = state.laneArchivedRevisions?.[key] ?? -Infinity;
        const prevMax = Math.max(prevActiveRev, prevArchivedRev);
        const hasIncomingActive = action.revisions !== undefined && Object.prototype.hasOwnProperty.call(action.revisions, key);
        const hasIncomingArchived = action.archivedRevisions !== undefined && Object.prototype.hasOwnProperty.call(action.archivedRevisions, key);
        const incomingActiveRev = hasIncomingActive ? action.revisions![key]! : -Infinity;
        const incomingArchivedRev = hasIncomingArchived ? action.archivedRevisions![key]! : -Infinity;

        if (hasIncomingArchived && incomingArchivedRev >= prevMax) {
          continue;
        }
        if (hasIncomingActive && incomingActiveRev > prevArchivedRev && prevArchivedRev > -Infinity && incomingActiveRev >= prevMax) {
          delete archivedRevisions[key];
          continue;
        }
        if (prevArchivedRev >= prevActiveRev && prevArchivedRev > -Infinity) {
          if (action.completeSnapshot && action.hasArchivedList && !hasIncomingActive && !hasIncomingArchived) {
            delete archivedRevisions[key];
            continue;
          }
          if (incomingActiveRev <= prevArchivedRev) {
            rows[key] = "archived";
            delete pinnedTabs[key];
            delete pullRequests[key];
            delete revisions[key];
            archivedRevisions[key] = prevArchivedRev;
            continue;
          }
        }
        if (action.completeSnapshot && !hasIncomingActive && !hasIncomingArchived) {
          continue;
        }
        if (
          incomingActiveRev < prevActiveRev ||
          (incomingActiveRev === prevActiveRev && action.frameRevisions?.[key] === prevActiveRev)
        ) {
          if (state.laneLifecycle?.[key] !== undefined) rows[key] = state.laneLifecycle[key];
          if (state.lanePinnedTabs?.[key]) pinnedTabs[key] = state.lanePinnedTabs[key];
          else delete pinnedTabs[key];
          pullRequests[key] = state.lanePullRequests?.[key] ?? null;
          revisions[key] = prevActiveRev;
        }
      }

      // Section-level order freshness: evaluate union of incoming & prior sections and keys.
      const order: Record<string, string[]> = {};
      const acceptedSections = new Set<string>();
      const allSections = new Set([
        ...Object.keys(action.order),
        ...Object.keys(state.laneOrder ?? {}),
      ]);
      for (const ws of allSections) {
        const incomingOrder = action.order[ws];
        const priorOrder = state.laneOrder?.[ws];
        const sectionKeys = new Set([...(incomingOrder ?? []), ...(priorOrder ?? [])]);
        let regressed = false;
        let advanced = false;
        let hasFrameProtected = false;
        for (const key of sectionKeys) {
          const prevMax = Math.max(
            state.laneRevisions?.[key] ?? -Infinity,
            state.laneArchivedRevisions?.[key] ?? -Infinity,
          );
          const hasIncomingActive = action.revisions !== undefined && Object.prototype.hasOwnProperty.call(action.revisions, key);
          const hasIncomingArchived = action.archivedRevisions !== undefined && Object.prototype.hasOwnProperty.call(action.archivedRevisions, key);
          const incomingArchivedRev = hasIncomingArchived ? action.archivedRevisions![key]! : -Infinity;
          if (hasIncomingArchived && incomingArchivedRev >= prevMax) {
            if (incomingArchivedRev > prevMax) advanced = true;
            continue;
          }
          if (action.completeSnapshot && !hasIncomingActive && !hasIncomingArchived) {
            if (priorOrder?.includes(key)) advanced = true;
            continue;
          }
          const incomingActiveRev = hasIncomingActive ? action.revisions![key]! : -Infinity;
          if (incomingActiveRev < prevMax) {
            regressed = true;
            break;
          }
          if (incomingActiveRev > prevMax) {
            advanced = true;
          } else if (
            incomingActiveRev === prevMax &&
            prevMax > -Infinity &&
            action.frameRevisions?.[key] === prevMax
          ) {
            hasFrameProtected = true;
          }
        }
        const acceptIncoming = !regressed && (advanced || !hasFrameProtected);
        if (acceptIncoming && incomingOrder !== undefined) {
          acceptedSections.add(ws);
        }
        const chosen = acceptIncoming ? incomingOrder : priorOrder;
        if (chosen !== undefined) {
          order[ws] = chosen;
        }
      }

      // Advance `previousRevision` on open 5 s undo entries when a reorder bumped revision
      // without changing the row's server state or pin set, preventing spurious 409 conflicts.
      let lanePending = state.lanePending;
      if (lanePending && Object.keys(lanePending).length > 0) {
        let pendingChanged = false;
        const nextPending: Record<string, PendingLaneLifecycle> = { ...lanePending };
        for (const [key, entry] of Object.entries(lanePending)) {
          const incomingRev = revisions[key];
          if (incomingRev === undefined || incomingRev <= entry.previousRevision) continue;
          const prevState = entry.previous ?? "active";
          const sameState = (rows[key] ?? "active") === prevState;
          const prevPins = state.lanePinnedTabs?.[key] ?? [];
          const nextPins = pinnedTabs[key] ?? [];
          const samePins = prevPins.length === nextPins.length && prevPins.every((id, i) => id === nextPins[i]);
          if (sameState && samePins) {
            nextPending[key] = { ...entry, previousRevision: incomingRev };
            pendingChanged = true;
          }
        }
        if (pendingChanged) lanePending = nextPending;
      }

      // A newer accepted server section supersedes any rejected outbox entry for that section.
      let laneOrderOutbox = state.laneOrderOutbox;
      if (action.clearRejectedSections && laneOrderOutbox && Object.keys(laneOrderOutbox).length > 0) {
        let outboxChanged = false;
        const nextOutbox: Record<string, PendingWorktreeOrderEntry> = { ...laneOrderOutbox };
        for (const [groupId, entry] of Object.entries(laneOrderOutbox)) {
          if (entry.status !== "rejected") continue;
          const projectedSection = action.projectedSectionsByGroup?.[groupId];
          if (
            acceptedSections.has(entry.sectionId) ||
            (projectedSection !== undefined && acceptedSections.has(projectedSection))
          ) {
            delete nextOutbox[groupId];
            outboxChanged = true;
          }
        }
        if (outboxChanged) laneOrderOutbox = nextOutbox;
      }

      // The first answer that carries key format 2 switches this session to qualified keys, and an
      // answer without the field (an older holder) never switches it back.
      const laneKeyFormat = action.keyFormat === QUALIFIED_LANE_KEY_FORMAT ? QUALIFIED_LANE_KEY_FORMAT : state.laneKeyFormat;
      const laneModelRevision = action.modelRevision !== undefined
        ? (action.fromReconcile ? action.modelRevision : Math.max(state.laneModelRevision ?? -Infinity, action.modelRevision))
        : state.laneModelRevision;
      const { laneHolderUnreachable: _reached, laneArchivedRevisions: _archived, ...answered } = state;
      return {
        ...answered,
        laneLifecycle: rows,
        lanePinnedTabs: pinnedTabs,
        laneOrder: order,
        lanePullRequests: pullRequests,
        laneRevisions: revisions,
        ...(Object.keys(archivedRevisions).length > 0 ? { laneArchivedRevisions: archivedRevisions } : {}),
        ...(laneModelRevision !== undefined ? { laneModelRevision } : {}),
        ...(lanePending !== undefined ? { lanePending } : {}),
        ...(laneOrderOutbox !== undefined ? { laneOrderOutbox } : {}),
        ...(laneKeyFormat !== undefined ? { laneKeyFormat } : {}),
      };
    }
    case "SET_WORKTREE_ORDER_OUTBOX": {
      if (state.laneOrderOutbox !== undefined && JSON.stringify(state.laneOrderOutbox) === JSON.stringify(action.outbox)) {
        return state;
      }
      return { ...state, laneOrderOutbox: action.outbox };
    }
    case "SET_LOCAL_WORKTREE_ORDER": {
      if (state.localWorktreeOrder !== undefined && JSON.stringify(state.localWorktreeOrder) === JSON.stringify(action.order)) {
        return state;
      }
      return { ...state, localWorktreeOrder: action.order };
    }
    case "SET_LANE_HOLDER_UNREACHABLE": {
      if (action.unreachable) return state.laneHolderUnreachable ? state : { ...state, laneHolderUnreachable: true };
      if (!state.laneHolderUnreachable) return state;
      const { laneHolderUnreachable: _cleared, ...reachable } = state;
      return reachable;
    }
    case "SET_LANE_OWNERS": {
      if (JSON.stringify(state.laneOwners ?? null) === JSON.stringify(action.owners ?? null)) return state;
      if (action.owners) return { ...state, laneOwners: action.owners };
      const { laneOwners: _dropped, ...rest } = state;
      return rest;
    }
    case "BEGIN_LANE_LIFECYCLE": {
      const pending = action.pending;
      // Nothing is written here. The entry exists only so the sidebar can show the new state and
      // offer Undo; the server hears about it when the window closes (or at once on a commit).
      return { ...state, lanePending: { ...state.lanePending, [pending.worktreeKey]: pending } };
    }
    case "CANCEL_LANE_LIFECYCLE": {
      const pending = state.lanePending?.[action.worktreeKey];
      if (!pending) return state;
      const lanePending = { ...state.lanePending };
      delete lanePending[action.worktreeKey];
      // The row's state never changed in the store (the sidebar overlays `lanePending`), so
      // there is nothing to roll back; leaving `laneLifecycle` alone keeps any newer server frame.
      return { ...state, lanePending };
    }
    case "COMMIT_LANE_LIFECYCLE": {
      const lanePending = { ...state.lanePending };
      delete lanePending[action.worktreeKey];
      const priorMax = Math.max(
        state.laneRevisions?.[action.worktreeKey] ?? -Infinity,
        state.laneArchivedRevisions?.[action.worktreeKey] ?? -Infinity,
      );
      if (action.revision < priorMax) return { ...state, lanePending };
      const delta = Math.max(0, action.revision - Math.max(0, priorMax));
      const nextModelRevision = state.laneModelRevision !== undefined
        ? state.laneModelRevision + delta
        : undefined;
      if (action.state === "archived") {
        const nextRevisions = { ...state.laneRevisions };
        delete nextRevisions[action.worktreeKey];
        const nextPinned = { ...state.lanePinnedTabs };
        delete nextPinned[action.worktreeKey];
        const nextOrder = state.laneOrder
          ? Object.fromEntries(
              Object.entries(state.laneOrder)
                .map(([ws, keys]) => [ws, keys.filter((k) => k !== action.worktreeKey)] as const)
                .filter(([, keys]) => keys.length > 0),
            )
          : undefined;
        return {
          ...state,
          lanePending,
          laneRevisions: nextRevisions,
          laneArchivedRevisions: { ...state.laneArchivedRevisions, [action.worktreeKey]: action.revision },
          ...(nextModelRevision !== undefined ? { laneModelRevision: nextModelRevision } : {}),
          laneLifecycle: { ...state.laneLifecycle, [action.worktreeKey]: "archived" },
          lanePinnedTabs: nextPinned,
          ...(nextOrder ? { laneOrder: nextOrder } : {}),
        };
      }
      const nextArchived = state.laneArchivedRevisions ? { ...state.laneArchivedRevisions } : undefined;
      if (nextArchived) delete nextArchived[action.worktreeKey];
      const { laneArchivedRevisions: _oldArchived, ...restState } = state;
      return {
        ...restState,
        lanePending,
        laneRevisions: { ...state.laneRevisions, [action.worktreeKey]: action.revision },
        ...(nextArchived && Object.keys(nextArchived).length > 0 ? { laneArchivedRevisions: nextArchived } : {}),
        ...(nextModelRevision !== undefined ? { laneModelRevision: nextModelRevision } : {}),
        laneLifecycle: { ...state.laneLifecycle, [action.worktreeKey]: action.state },
        lanePullRequests: { ...state.lanePullRequests, [action.worktreeKey]: action.pullRequest ?? null },
        lanePinnedTabs: action.pinnedTabs ? { ...state.lanePinnedTabs, [action.worktreeKey]: action.pinnedTabs } : state.lanePinnedTabs,
      };
    }
    case "SPLIT_PANE": {
      const requestedTabLayout = state.layout.layoutsByTabId?.[action.tabId];
      const requestedLeafIds = requestedTabLayout ? collectLeafIds(requestedTabLayout.root) : null;
      // `targetLeafId` is optional on this action; normalize so the discriminator below can name
      // the requested leaf without widening `includes` to `string | undefined`.
      const requestedTargetLeafId = action.targetLeafId ?? "";
      const layout = layoutReducer(state.layout, {
        type: "SPLIT_PANE",
        tabId: action.tabId,
        targetLeafId: action.targetLeafId,
        direction: action.direction,
        position: action.position,
        newLeafId: action.newLeafId,
        content: action.content,
        view: action.view,
        sessionId: action.session?.id ?? "",
      });
      if (layout === state.layout) {
        // The layout refused the split, so the session is deliberately not inserted below and the
        // caller's lifecycle reads `undefined` and returns. That refusal used to be invisible:
        // `splitPane` logs `split.pane.dispatched` unconditionally, so a no-op here is
        // indistinguishable from a split that succeeded and whose backend call went missing.
        switchDebug("split.pane.layout-noop", {
          reason: !requestedTabLayout
            ? `tab-not-in-layout:${action.tabId}`
            : !requestedLeafIds?.includes(requestedTargetLeafId)
              ? `target-leaf-not-in-layout:${requestedTargetLeafId}`
              : requestedLeafIds?.includes(action.newLeafId)
                ? `new-leaf-already-present:${action.newLeafId}`
                : "layout-unchanged",
          tabId: action.tabId,
          targetLeafId: action.targetLeafId,
          newLeafId: action.newLeafId,
          existingLeafIds: requestedLeafIds ? requestedLeafIds.join("|") : "-",
        });
        return state;
      }
      return {
        ...state,
        // A content-driven split (browser, remote desktop) registers no session: inserting a
        // placeholder would hand ensureSessionBackends a spawn target with no backend and no
        // spawn intent, and it would open a real PTY for a pane that is not a terminal.
        sessions: action.session
          ? { ...state.sessions, [action.session.id]: action.session }
          : state.sessions,
        layout,
      };
    }
    case "MOVE_TAB_TO_GROUP": {
      const layout = layoutReducer(state.layout, action);
      if (layout === state.layout) return state;
      return { ...state, layout };
    }
    case "MOVE_TAB_TO_SPLIT": {
      const layout = layoutReducer(state.layout, action);
      if (layout === state.layout) return state;
      return { ...state, layout };
    }
    case "MOVE_TAB_TO_PANE_SPLIT": {
      const layout = moveTabIntoPaneSplit(
        state.layout,
        action.sourceTabId,
        action.targetTabId,
        action.targetLeafId,
        action.direction,
        action.position,
        undefined,
        action.movedLeafId,
      );
      if (layout === state.layout) return state;
      return { ...state, layout };
    }
    case "DETACH_PANE_TO_TAB": {
      const layout = layoutReducer(state.layout, action);
      if (layout === state.layout) return state;
      return { ...state, layout };
    }
    case "CLOSE_PANE": {
      const tab = state.layout.tabs.find((candidate) => candidate.id === action.tabId);
      const tabLayout = state.layout.layoutsByTabId?.[action.tabId];
      if (!tab || !tabLayout) return state;
      if (tabLayout.root.type === "leaf" && tabLayout.root.leafId === action.leafId) {
        return workspaceReducer(state, { type: "CLOSE_TAB", tabId: action.tabId });
      }
      const closingSessionId = tabLayout.sessionIdsByLeafId[action.leafId];
      const layout = layoutReducer(state.layout, {
        type: "CLOSE_PANE",
        tabId: action.tabId,
        leafId: action.leafId,
      });
      if (layout === state.layout) return state;

      const candidateState: WorkspaceState = { ...state, layout };
      if (!closingSessionId || isSessionReferenced(candidateState, closingSessionId)) return candidateState;
      const sessions = { ...state.sessions };
      if (!localSplitIntent(sessions[closingSessionId])) delete sessions[closingSessionId];
      const activityBySessionId = { ...(state.activityBySessionId ?? {}) };
      delete activityBySessionId[closingSessionId];
      return { ...candidateState, sessions, activityBySessionId };
    }
    case "SESSION_CLOSED": {
      const closed = new Set(action.sessionId ? [action.sessionId] : []);
      for (const session of Object.values(state.sessions)) {
        if (action.backendSessionId && session.backendSessionId === action.backendSessionId) closed.add(session.id);
      }
      const base = withoutActiveWorktreeCopy(state);
      let next = base;
      for (const layout of [base.layout, ...Object.values(base.worktreeLayouts ?? {})]) {
        for (const tab of layout.tabs) {
          const tabLayout = layout.layoutsByTabId[tab.id];
          const all = tabLayout ? collectLeafIds(tabLayout.root) : [];
          const leafIds = all.filter((leafId) => closed.has(tabLayout?.sessionIdsByLeafId[leafId] ?? ""));
          const ownsSession = isTerminalTab(tab) && closed.has(tab.sessionId);
          if (leafIds.length === 0 && !(ownsSession && all.length === 0)) continue;
          // A pinned tab left with no pane would only be blank, so it closes too.
          if (leafIds.length === all.length) {
            next = workspaceReducer(next, { type: "CLOSE_TAB", tabId: tab.id });
            continue;
          }
          next = updateLayoutHoldingTab(next, tab.id, (current) => {
            let updated = current;
            for (const leafId of leafIds) updated = layoutReducer(updated, { type: "CLOSE_PANE", tabId: tab.id, leafId });
            return updated;
          });
        }
      }
      const sessions = { ...next.sessions };
      const activityBySessionId = { ...(next.activityBySessionId ?? {}) };
      let changed = next !== state;
      for (const sessionId of closed) {
        if (!sessions[sessionId] || localSplitIntent(sessions[sessionId])) continue;
        delete sessions[sessionId];
        delete activityBySessionId[sessionId];
        changed = true;
      }
      return changed ? { ...next, sessions, activityBySessionId } : state;
    }
    case "BROWSER_SESSION_GONE": {
      // Only browser leaves showing this session go. A terminal pane in the same tab keeps its
      // session (no PTY is closed here), and a tab left with no pane at all is closed outright,
      // pinned or not: a pinned tab with no session would only be a blank pane.
      let next = withoutActiveWorktreeCopy(state);
      const layouts = [next.layout, ...Object.values(next.worktreeLayouts ?? {})];
      for (const layout of layouts) {
        for (const tab of layout.tabs) {
          const leafIds = browserLeafIdsForTab(layout, tab.id, action.browserId);
          const ownsSession = tab.kind === "browser" && tab.browserId === action.browserId;
          if (leafIds.length === 0 && !ownsSession) continue;
          const tabLayout = layout.layoutsByTabId[tab.id];
          const remaining = tabLayout ? collectLeafIds(tabLayout.root).filter((leafId) => !leafIds.includes(leafId)) : [];
          // A legacy browser tab may name the session without a browser leaf: it closes only when
          // no terminal pane would go with it.
          const holdsTerminal = leafIds.length === 0 && getTabSessionIdsForLayout(layout, tab.id).size > 0;
          if (remaining.length === 0 || (leafIds.length === 0 && !holdsTerminal)) {
            next = workspaceReducer(next, { type: "CLOSE_TAB", tabId: tab.id });
            continue;
          }
          next = updateLayoutHoldingTab(next, tab.id, (current) => {
            let updated = current;
            for (const leafId of leafIds) updated = layoutReducer(updated, { type: "CLOSE_PANE", tabId: tab.id, leafId });
            return ownsSession ? retypeTabToSurvivingPane(updated, tab.id) : updated;
          });
        }
      }
      return next;
    }
    case "CLOSE_TAB": {
      const closingSessionIds = getTabSessionIds(state, action.tabId);
      const sessions = { ...state.sessions };
      const activityBySessionId = { ...(state.activityBySessionId ?? {}) };
      for (const sessionId of closingSessionIds) {
        if (isSessionReferencedOutsideTab(state, sessionId, action.tabId)) continue;
        if (!localSplitIntent(sessions[sessionId])) delete sessions[sessionId];
        delete activityBySessionId[sessionId];
      }
      if (action.replacement?.session) sessions[action.replacement.session.id] = action.replacement.session;

      const inActiveLayout = state.layout.tabs.some((t) => t.id === action.tabId);
      let layout = state.layout;
      let worktreeLayouts = state.worktreeLayouts;

      if (inActiveLayout) {
        layout = layoutReducer(state.layout, {
          type: "CLOSE_TAB",
          tabId: action.tabId,
          replacementTab: action.replacement?.tab,
        });
      } else if (worktreeLayouts) {
        const nextWorktreeLayouts = { ...worktreeLayouts };
        for (const [wtPath, parkedLayout] of Object.entries(nextWorktreeLayouts)) {
          if (parkedLayout.tabs.some((t) => t.id === action.tabId)) {
            nextWorktreeLayouts[wtPath] = layoutReducer(parkedLayout, {
              type: "CLOSE_TAB",
              tabId: action.tabId,
              replacementTab: action.replacement?.tab,
            });
          }
        }
        worktreeLayouts = nextWorktreeLayouts;
      }

      return {
        ...state,
        sessions,
        activityBySessionId,
        layout,
        worktreeLayouts,
      };
    }
    case "UPDATE_FILE_TAB":
      return {
        ...state,
        layout: layoutReducer(state.layout, action),
      };
    case "ACTIVATE_TAB": {
      if (state.layout.tabs.some((tab) => tab.id === action.tabId)) {
        return acknowledgeTabCompletions(
          {
            ...state,
            layout: layoutReducer(state.layout, { type: "ACTIVATE_TAB", tabId: action.tabId }),
          },
          action.tabId,
        );
      }
      for (const [wtPath, parkedLayout] of Object.entries(state.worktreeLayouts ?? {})) {
        if (parkedLayout.tabs.some((tab) => tab.id === action.tabId)) {
          const nextWorktreeLayouts = { ...(state.worktreeLayouts ?? {}) };
          if (state.activeWorktreePath) {
            const previous = findWorktreeLayoutEntry(nextWorktreeLayouts, state.activeWorktreePath);
            nextWorktreeLayouts[previous?.[0] ?? state.activeWorktreePath] = state.layout;
          }
          delete nextWorktreeLayouts[wtPath];
          const nextLayout = layoutReducer(parkedLayout, { type: "ACTIVATE_TAB", tabId: action.tabId });
          return acknowledgeTabCompletions(
            {
              ...state,
              activeWorktreePath: wtPath,
              layout: nextLayout,
              worktreeLayouts: nextWorktreeLayouts,
            },
            action.tabId,
          );
        }
      }
      return state;
    }
    case "SET_PANE_VIEW": {
      const layout = layoutReducer(state.layout, action);
      return layout === state.layout ? state : { ...state, layout };
    }
    case "SET_SESSION_EXECUTION_MODE": {
      const existing = state.sessions[action.sessionId];
      if (!existing) return state;
      const normalized = resolvePaneExecutionMode(action.executionMode);
      if (paneExecutionModesEqual(existing.executionMode, normalized)) return state;
      return {
        ...state,
        sessions: {
          ...state.sessions,
          [action.sessionId]: {
            ...existing,
            executionMode: normalized,
          },
        },
      };
    }
    case "FOCUS_PANE": {
      const layout = layoutReducer(state.layout, { type: "FOCUS_PANE", tabId: action.tabId, leafId: action.leafId });
      return acknowledgeTabCompletions({ ...state, layout }, action.tabId);
    }
    case "FOCUS_EXISTING_SESSION": {
      if (!state.sessions[action.sessionId]) return state;
      const found = locateSessionAcrossLayouts(state, action.sessionId);
      if (!found) return state;

      let working = state;
      if (found.worktreePath && found.worktreePath !== state.activeWorktreePath) {
        const nextWorktreeLayouts = { ...(state.worktreeLayouts ?? {}) };
        if (state.activeWorktreePath) nextWorktreeLayouts[state.activeWorktreePath] = state.layout;
        const nextLayout = nextWorktreeLayouts[found.worktreePath];
        delete nextWorktreeLayouts[found.worktreePath];
        working = { ...state, activeWorktreePath: found.worktreePath, layout: nextLayout, worktreeLayouts: nextWorktreeLayouts };
      }

      let layout = found.leafId
        ? layoutReducer(working.layout, { type: "FOCUS_PANE", tabId: found.tabId, leafId: found.leafId })
        : layoutReducer(working.layout, { type: "ACTIVATE_TAB", tabId: found.tabId });

      if (found.leafId) {
        const tabLayout = layout.layoutsByTabId?.[found.tabId];
        if (tabLayout && tabLayout.expandedLeafId && tabLayout.expandedLeafId !== found.leafId) {
          layout = layoutReducer(layout, { type: "TOGGLE_PANE_EXPANDED", tabId: found.tabId, leafId: found.leafId });
        }
      }

      return acknowledgeTabCompletions({ ...working, layout }, found.tabId);
    }
    case "TOGGLE_PANE_EXPANDED": {
      const layout = layoutReducer(state.layout, {
        type: "TOGGLE_PANE_EXPANDED",
        tabId: action.tabId,
        leafId: action.leafId,
      });
      return layout === state.layout ? state : { ...state, layout };
    }
    case "SET_PANE_RATIO": {
      const layout = layoutReducer(state.layout, {
        type: "SET_PANE_RATIO",
        tabId: action.tabId,
        path: action.path,
        ratio: action.ratio,
        isolated: action.isolated,
        seam: action.seam,
      });
      return layout === state.layout ? state : { ...state, layout };
    }
    case "SET_TAB_GROUP_RATIO": {
      const layout = layoutReducer(state.layout, { type: "SET_TAB_GROUP_RATIO", path: action.path, ratio: action.ratio });
      return layout === state.layout ? state : { ...state, layout };
    }
    case "EQUALIZE_TAB_GROUP_RUN": {
      const layout = layoutReducer(state.layout, action);
      return layout === state.layout ? state : { ...state, layout };
    }
    case "EQUALIZE_PANE_RUN": {
      const layout = layoutReducer(state.layout, action);
      return layout === state.layout ? state : { ...state, layout };
    }
    case "SWAP_PANES": {
      const layout = layoutReducer(state.layout, { type: "SWAP_PANES", tabId: action.tabId, sourceLeafId: action.sourceLeafId, targetLeafId: action.targetLeafId });
      return layout === state.layout ? state : { ...state, layout };
    }
    case "SUPPRESS_NEXT_ATTENTION": {
      return {
        ...state,
        attentionSuppressions: {
          ...(state.attentionSuppressions ?? {}),
          [action.sessionId]: Date.now(),
        },
      };
    }
    case "SESSION_REMOTE_STATUS": {
      const sessions = { ...state.sessions };
      const lostSessionIds: string[] = [];
      let changed = false;
      for (const [id, session] of Object.entries(sessions)) {
        if (session.backendSessionId !== action.status.sessionId || !isRemoteWorkspaceId(session.workspaceId)) continue;
        // Only an expired target failure confirms process loss. Retry exhaustion also emits an
        // expired state, but its transport failure leaves process ownership uncertain.
        // A raw `missing` only says the daemon we queried does not know this session, which can be
        // transient, so it must not be read as process death. Recovery confirms it across attempts
        // (`SSH_MISSING_CONFIRMATIONS`) and then reports `expired` with a `missing` failure: the
        // daemon can never reattach that id, so the pane resumes like any other lost remote pane.
        // `disconnected`/`reconnecting` is only the control channel dropping: the remote agent
        // keeps working and its activity must survive.
        const failureKind = action.status.failure?.kind;
        // A pane ended with a notice is still the owner's. A restore in progress is reported as
        // `reconnecting`, so an expired target during one means the pane is gone; recovery has
        // stopped asking by then, and ignoring it would leave the pane restoring for ever.
        const lost = action.status.state === "expired" && (failureKind === "expired" || failureKind === "missing") &&
          !isPaneEnded(session.continuity);
        if (lost) {
          // Process death is not pane death: like a local pane whose PTY is gone, the pane keeps
          // its identity and agent on a standby backend and is resumed on the same remote host.
          lostSessionIds.push(id);
          sessions[id] = remoteSessionGone(session, action.status.failure);
          changed = true;
          continue;
        }
        // The status names the serving daemon, but a proxy pane stores the paired machine's epoch.
        const daemonEpoch = isPairedProxySessionId(session.backendSessionId) ? null : action.daemonEpoch;
        const epochChanged = daemonEpoch != null && daemonEpoch !== session.daemonEpoch;
        const restoreFailure = action.status.state === "expired" ? action.status.continuity ?? null : null;
        const lifecycle = action.status.state === "connected" ? "running" : restoreFailure ? "exited" : session.lifecycle;
        const clearsPause = action.status.state === "connected" && session.remoteAutoRetryPaused === true;
        const clearsRecovery = action.status.state === "connected" && (
          session.recoveryState != null
          || session.backendUnavailableReason != null
          || (session.reconnectLifecycle != null && session.reconnectLifecycle !== "idle")
          || session.reconnectError != null
        );
        // Nobody controls a session that is over.
        const clearsConflict = action.status.state === "expired" &&
          session.recoveryState?.phase === "blocked" && session.recoveryState.reason === "CONTROL_CONFLICT";
        // A repeated status must keep the state identity, or every repeat invalidates the
        // sidebar summaries of every mounted and parked workspace.
        if (!epochChanged
          && !clearsPause
          && !clearsRecovery
          && !clearsConflict
          && session.remoteConnectionState === action.status.state
          && session.remoteGeneration === action.status.generation
          && sameData(session.remoteFailure ?? null, action.status.failure ?? null)
          && sameData(session.remoteReplayGap ?? null, action.status.replayGap ?? null)
          && (!restoreFailure || sameData(session.continuity ?? null, restoreFailure))
          && session.lifecycle === lifecycle) continue;
        changed = true;
        if (restoreFailure) lostSessionIds.push(id);
        const { remoteAutoRetryPaused: _paused, ...rest } = session;
        sessions[id] = {
          ...(clearsPause ? rest : session),
          remoteConnectionState: action.status.state,
          remoteGeneration: action.status.generation,
          remoteFailure: action.status.failure,
          remoteReplayGap: action.status.replayGap,
          lifecycle,
          ...(restoreFailure ? { continuity: restoreFailure, processState: "standby" as const } : {}),
          ...(clearsConflict ? { recoveryState: null, backendUnavailableReason: null, reconnectLifecycle: "idle" as const } : {}),
          ...(action.status.state === "connected" && session.recoveryState != null ? { recoveryState: null } : {}),
          ...(action.status.state === "connected" && session.backendUnavailableReason != null ? { backendUnavailableReason: null } : {}),
          ...(action.status.state === "connected" && session.reconnectLifecycle != null && session.reconnectLifecycle !== "idle" ? { reconnectLifecycle: "idle" as const } : {}),
          ...(action.status.state === "connected" && session.reconnectError != null ? { reconnectError: null } : {}),
          ...(daemonEpoch != null ? { daemonEpoch } : {}),
          ...(epochChanged ? { lastOutputSequence: null } : {}),
        };
      }
      if (!changed) return state;
      return settleActivityForDeadSessions({ ...state, sessions }, lostSessionIds);
    }
    case "SESSION_REMOTE_RECOVERY_PAUSED": {
      let sessions: WorkspaceState["sessions"] | null = null;
      for (const [id, session] of Object.entries(state.sessions)) {
        if (session.backendSessionId !== action.backendSessionId || !isRemoteWorkspaceId(session.workspaceId)) continue;
        if ((session.remoteAutoRetryPaused === true) === action.paused) continue;
        sessions ??= { ...state.sessions };
        const { remoteAutoRetryPaused: _paused, ...rest } = session;
        sessions[id] = action.paused ? { ...rest, remoteAutoRetryPaused: true } : rest;
      }
      return sessions ? { ...state, sessions } : state;
    }
    case "PANE_CONTINUITY": {
      const session = state.sessions[action.sessionId];
      if (!session || session.backendSessionId !== action.backendSessionId) return state;
      // The owner's own session is recorded, so the next answer is about the session it holds now.
      return { ...state, sessions: { ...state.sessions, [session.id]: {
        ...session,
        continuity: action.continuity,
        ...(action.owner ? { ownerSessionId: action.owner.sessionId, daemonEpoch: action.owner.daemonEpoch } : {}),
        ...(action.reconnecting
          ? { remoteConnectionState: "reconnecting" as const, recoveryState: null, backendUnavailableReason: null }
          : {}),
        // An ended pane the owner is bringing back is no longer over.
        ...(action.reconnecting && session.lifecycle === "exited" ? { lifecycle: "starting" as const } : {}),
        ...(action.ended
          ? { lifecycle: "exited" as const, processState: "standby" as const,
              remoteConnectionState: "disconnected" as const, reconnectLifecycle: "idle" as const, recoveryState: null,
              // Why it was blocked no longer matters once it is over.
              ...(session.recoveryState?.phase === "blocked" ? { backendUnavailableReason: null, remoteFailure: null } : {}) }
          : {}),
      } } };
    }
    case "LAST_SESSION_ANSWERED": {
      const session = state.sessions[action.sessionId];
      if (!session || askedLastSession(session) !== action.lastBackendSessionId) return state;
      const { recoveryState: _asked, ...rest } = session;
      const answered: Partial<TerminalSession> = action.answer === "ended"
        ? { recoveryState: { phase: "exited", reason: "remote_session_gone" } }
        : action.answer === "unknown"
        ? { remoteConnectionState: "disconnected", recoveryState: { phase: "startFailed", reason: TERMINAL_UNCONFIRMED } }
        : { remoteConnectionState: action.answer };
      return { ...state, sessions: { ...state.sessions, [session.id]: { ...rest, ...answered } } };
    }
    case "REMOTE_SESSION_GONE": {
      const session = state.sessions[action.sessionId];
      if (!session || session.backendSessionId !== action.backendSessionId ||
          (!isPairedWorkspaceId(session.workspaceId) && !isRemoteWorkspaceId(session.workspaceId))) return state;
      // An ended continuity is itself the owner's record of the end.
      if (!action.endRecorded && isPaneEnded(session.continuity)) return state;
      return settleActivityForDeadSessions({ ...state, sessions: {
        ...state.sessions,
        [session.id]: remoteSessionGone(session, session.remoteFailure ?? null, action.endRecorded === true),
      } }, [session.id]);
    }
    case "REMOTE_SESSION_EXITED": {
      const session = state.sessions[action.sessionId];
      if (!session || session.backendSessionId !== action.backendSessionId ||
          (!isPairedWorkspaceId(session.workspaceId) && !isRemoteWorkspaceId(session.workspaceId))) return state;
      return settleActivityForDeadSessions({
        ...state,
        sessions: {
          ...state.sessions,
          [session.id]: {
            ...session,
            lifecycle: "exited",
            backendSessionId: null,
            ...retainedLastBackendSessionId(session),
            backendUnavailableReason: null,
            remoteConnectionState: "expired",
            remoteFailure: null,
            remoteReplayGap: null,
            recoveryState: null,
            reconnectLifecycle: "idle",
            reconnectError: null,
          },
        },
      }, [session.id]);
    }
    case "LOCAL_SESSIONS_RECONCILED": {
      let changed = false;
      const deadSessionIds: string[] = [];
      const sessions = { ...state.sessions };
      for (const [id, session] of Object.entries(sessions)) {
        if (session.remoteConnectionState !== "reconnecting") continue;
        if (isRemoteWorkspaceId(session.workspaceId) || isPairedWorkspaceId(session.workspaceId)) continue;
        changed = true;
        if (action.live === null) {
          sessions[id] = { ...session, remoteConnectionState: "reconnecting" };
          continue;
        }
        const liveInfo = session.backendSessionId ? action.live.get(session.backendSessionId) : undefined;
        if (liveInfo && liveInfo.running !== false) {
          const epochChanged = liveInfo.daemonEpoch != null && liveInfo.daemonEpoch !== session.daemonEpoch;
          const liveIncarnation = liveInfo.incarnation ?? null;
          const sessionIncarnation = session.incarnation ?? null;
          const sameIncarnationProven = sessionIncarnation && liveIncarnation && sessionIncarnation === liveIncarnation;
          if (!sameIncarnationProven) {
            sessions[id] = {
              ...session,
              remoteConnectionState: sessionIncarnation && liveIncarnation ? "disconnected" : "reconnecting",
              reconnectLifecycle: sessionIncarnation && liveIncarnation ? "failed" : "idle",
            };
          } else {
            sessions[id] = {
              ...session,
              remoteConnectionState: undefined,
              lifecycle: "running",
              ...(liveInfo.daemonEpoch != null ? { daemonEpoch: liveInfo.daemonEpoch } : {}),
              ...(epochChanged ? { lastOutputSequence: null } : {}),
              ...(liveIncarnation ? { incarnation: liveIncarnation } : {}),
            };
          }
        } else if (
          liveInfo?.recoveryAuthority &&
          liveInfo.recoveryAuthority.status === "affirmative_exit" &&
          liveInfo.incarnation &&
          session.incarnation &&
          liveInfo.incarnation === session.incarnation
          && liveInfo.recoveryAuthority.incarnation === session.incarnation
          && Boolean(session.daemonEpoch && liveInfo.recoveryAuthority.daemonEpoch === session.daemonEpoch && liveInfo.daemonEpoch === session.daemonEpoch)
        ) {
          deadSessionIds.push(id);
          sessions[id] = {
            ...session,
            lifecycle: "exited",
            backendSessionId: null,
            ...retainedLastBackendSessionId(session),
            remoteConnectionState: undefined,
            reconnectLifecycle: "idle",
            exitCode: liveInfo.recoveryAuthority.exitCode ?? null,
            exitReason: liveInfo.recoveryAuthority.processExitReason ?? null,
            backendUnavailableReason: liveInfo.recoveryAuthority.exitReason ?? null,
          };
        } else {
          sessions[id] = {
            ...session,
            remoteConnectionState: "reconnecting",
            reconnectLifecycle: "idle",
          };
        }
      }
      if (!changed) return state;
      return settleActivityForDeadSessions({ ...state, sessions }, deadSessionIds);
    }
    case "SESSION_LIFECYCLE": {
      const matchedSessionIds: string[] = [];
      const sessions = Object.fromEntries(
        Object.entries(state.sessions).map(([id, session]) => {
          if (session.backendSessionId !== action.backendSessionId) return [id, session];
          // For terminal exit/failed lifecycle events:
          if (action.lifecycle === "exited" || action.lifecycle === "failed") {
            // Proven matching current incarnation context is required to establish exit.
            // An unfenced lifecycle event (missing incarnation or mismatched incarnation)
            // must NOT kill the pane; it requests reconcile safely instead.
            const hasProvenIncarnationContext = Boolean(
              action.incarnation &&
              session.incarnation &&
              action.incarnation === session.incarnation
            );
            const matchesEpoch = Boolean(
              action.daemonEpoch && session.daemonEpoch && action.daemonEpoch === session.daemonEpoch
            );

            if (!hasProvenIncarnationContext || !matchesEpoch) {
              // Unfenced lifecycle event triggers reconcile safely, preserving backendSessionId & activity
              return [id, { ...session, remoteConnectionState: "reconnecting" }];
            }
          }
          if (isRemoteWorkspaceId(session.workspaceId) && action.lifecycle === "exited") {
            return [id, { ...session, remoteConnectionState: "reconnecting", remoteGeneration: null }];
          }
          matchedSessionIds.push(id);
          const dead = action.lifecycle === "exited" || action.lifecycle === "failed";
          return [
            id,
            {
              ...session,
              lifecycle: action.lifecycle,
              exitCode: action.lifecycle === "exited" ? action.exitCode ?? null : null,
              exitReason: action.lifecycle === "exited" ? action.exitReason ?? null : null,
              backendSessionId: dead ? null : session.backendSessionId,
              ...(dead ? retainedLastBackendSessionId(session) : {}),
              reconnectLifecycle: dead ? "idle" : session.reconnectLifecycle,
              ...(dead ? clearedTransportState(session) : {}),
            },
          ];
        }),
      ) as Record<string, TerminalSession>;
      let nextState: WorkspaceState = { ...state, sessions };
      // `failed` is as terminal as `exited`: the PTY is gone either way, so an in-flight work
      // claim can never be retired by a later event and must settle here.
      if (action.lifecycle === "exited" || action.lifecycle === "failed") {
        nextState = settleActivityForDeadSessions(nextState, matchedSessionIds);
      }
      return nextState;
    }
    case "SESSION_AFFIRMATIVE_EXIT": {
      const session = state.sessions[action.sessionId];
      if (!session) return state;
      if (session.backendSessionId !== action.backendSessionId) return state;
      // Strict affirmative proof requirement: missing or mismatched incarnation rejected
      if (!action.incarnation || !session.incarnation || action.incarnation !== session.incarnation) {
        return state;
      }
      // Complete captured authority context required: missing epoch or missing token must not become positive exit
      if (!action.daemonEpoch || !session.daemonEpoch || action.daemonEpoch !== session.daemonEpoch) {
        return state;
      }
      if (
        action.token === undefined ||
        action.token === null ||
        session.recoveryToken === undefined ||
        session.recoveryToken === null ||
        action.token !== session.recoveryToken
      ) {
        return state;
      }
      if (!action.key || !session.recoveryKey || action.key !== session.recoveryKey) {
        return state;
      }
      const updatedSession: TerminalSession = {
        ...session,
        lifecycle: "exited",
        exitCode: action.exitCode ?? null,
        exitReason: action.exitReason ?? null,
        backendSessionId: null,
        ...retainedLastBackendSessionId(session),
        reconnectLifecycle: "idle",
        ...clearedTransportState(session),
        backendUnavailableReason: action.reason ?? null,
        recoveryState: { phase: "exited", reason: action.reason ?? null },
      };
      let nextState: WorkspaceState = {
        ...state,
        sessions: {
          ...state.sessions,
          [action.sessionId]: updatedSession,
        },
      };
      nextState = settleActivityForDeadSessions(nextState, [action.sessionId]);
      return nextState;
    }
    case "SESSION_CONFIRMED_ABSENT": {
      const session = state.sessions[action.sessionId];
      if (!session || session.backendSessionId !== action.backendSessionId ||
          session.recoveryKey !== action.key || session.recoveryToken !== action.token) return state;
      // Same settled shape as an affirmative exit: the pane offers a new shell, and an agent pane
      // keeps its agent and provider session so it can resume the conversation.
      return settleActivityForDeadSessions({ ...state, sessions: { ...state.sessions, [session.id]: {
        ...session,
        lifecycle: "exited",
        backendSessionId: null,
        ...retainedLastBackendSessionId(session),
        reconnectLifecycle: "idle",
        ...clearedTransportState(session),
        backendUnavailableReason: "absent",
        recoveryState: { phase: "exited", reason: "absent" },
      } } }, [session.id]);
    }
    case "SESSION_BACKEND_UNAVAILABLE": {
      const session = state.sessions[action.sessionId];
      if (!session) return state;
      // Explicit spawn rejection has no retained process whose status is uncertain.
      if (action.spawnFailed && action.backendSessionId === null && session.backendSessionId === null) {
        return settleActivityForDeadSessions({ ...state, sessions: { ...state.sessions, [session.id]: {
          ...session, lifecycle: "exited", reconnectLifecycle: "idle",
          remoteConnectionState: "disconnected", backendUnavailableReason: action.reason ?? null,
          recoveryState: { phase: "startFailed", reason: action.reason },
        } } }, [session.id]);
      }
      if (action.backendSessionId !== null) {
        if (session.backendSessionId !== action.backendSessionId) return state;
      } else {
        if (session.backendSessionId !== null) return state;
      }
      if (action.bindingKey) {
        const expected = [
          session.backendSessionId ?? "",
          session.daemonEpoch ?? "",
          session.remoteGeneration ?? "",
          session.incarnation ?? "",
        ].join(":");
        if (action.bindingKey !== expected) {
          return state;
        }
      }

      const sessionHasOwnerContext = (session.recoveryKey !== undefined && session.recoveryKey !== null) ||
                                     (session.recoveryToken !== undefined && session.recoveryToken !== null);
      const actionHasAttemptEvidence = (action.attemptKey !== undefined && action.attemptKey !== null) ||
                                       (action.attemptToken !== undefined && action.attemptToken !== null);

      if (sessionHasOwnerContext || actionHasAttemptEvidence) {
        // Strict verification against current recovery owner key and token (no coercion, no fail-open):
        if (
          !action.attemptKey ||
          !session.recoveryKey ||
          action.attemptKey !== session.recoveryKey ||
          action.attemptToken === undefined ||
          action.attemptToken === null ||
          session.recoveryToken === undefined ||
          session.recoveryToken === null ||
          action.attemptToken !== session.recoveryToken
        ) {
          return state; // Stale, mismatched, or absent key/token rejected (INV-7)
        }

        if (localSplitIntent(session)) {
          return {
            ...state,
            sessions: {
              ...state.sessions,
              [session.id]: {
                ...session,
                reconnectLifecycle: "failed",
                recoveryState: { phase: "blocked", reason: action.reason },
                reconnectError: {
                  code: "INTERNAL_ERROR",
                  message: action.reason,
                  details: { delivery: "confirmed", stage: "presentation" },
                },
              },
            },
          };
        }

        if (isRemoteWorkspaceId(session.workspaceId)) {
          return {
            ...state,
            sessions: {
              ...state.sessions,
              [action.sessionId]: {
                ...session,
                remoteConnectionState: "disconnected",
                remoteGeneration: null,
                remoteFailure: {
                  kind: "network",
                  message: action.reason ?? "Couldn't connect to the terminal.",
                },
                reconnectLifecycle: action.outcome === "blocked" ? "failed" : (session.reconnectLifecycle ?? "idle"),
                backendUnavailableReason: action.reason ?? null,
                recoveryState: action.recoveryState ?? { phase: action.outcome === "blocked" ? "blocked" : "recovering", reason: action.reason },
              },
            },
          };
        }

        const updatedSession: TerminalSession = {
          ...session,
          remoteConnectionState: "reconnecting",
          reconnectLifecycle: action.outcome === "blocked" ? "failed" : (session.reconnectLifecycle ?? "idle"),
          backendUnavailableReason: action.reason ?? null,
          recoveryState: action.recoveryState ?? { phase: action.outcome === "blocked" ? "blocked" : "recovering", reason: action.reason },
        };

        return {
          ...state,
          sessions: {
            ...state.sessions,
            [action.sessionId]: updatedSession,
          },
        };
      } else {
        // Legacy path (neither session nor action has recoveryKey/recoveryToken):
        if (localSplitIntent(session)) {
          return {
            ...state,
            sessions: {
              ...state.sessions,
              [session.id]: {
                ...session,
                reconnectLifecycle: "failed",
                recoveryState: { phase: "blocked", reason: action.reason },
                reconnectError: {
                  code: "INTERNAL_ERROR",
                  message: action.reason,
                  details: { delivery: "confirmed", stage: "presentation" },
                },
              },
            },
          };
        }

        if (isRemoteWorkspaceId(session.workspaceId)) {
          return {
            ...state,
            sessions: {
              ...state.sessions,
              [action.sessionId]: {
                ...session,
                remoteConnectionState: "disconnected",
                remoteGeneration: null,
                remoteFailure: {
                  kind: "network",
                  message: action.reason ?? "Couldn't connect to the terminal.",
                },
                reconnectLifecycle: session.reconnectLifecycle ?? "idle",
                backendUnavailableReason: action.reason ?? null,
                recoveryState: { phase: "recovering", reason: action.reason },
              },
            },
          };
        }

        return {
          ...state,
          sessions: {
            ...state.sessions,
            [action.sessionId]: {
              ...session,
              remoteConnectionState: "reconnecting",
              backendUnavailableReason: action.reason ?? null,
              recoveryState: { phase: "recovering", reason: action.reason },
            },
          },
        };
      }
    }
    case "SET_RECONNECT_LIFECYCLE": {
      const session = state.sessions[action.sessionId];
      if (!session) return state;
      // Never let a trailing background auto-resume attempt overwrite an already-live session
      // with "validating" or "failed" (e.g. AGENT_RESUME_INVALID from a race with another layer).
      if (
        action.lifecycle !== "idle" &&
        session.backendSessionId &&
        !isStandbyBackendSessionId(session.backendSessionId) &&
        session.lifecycle === "running" &&
        session.recoveryState == null
      ) {
        return state;
      }
      return {
        ...state,
        sessions: {
          ...state.sessions,
          [action.sessionId]: {
            ...session,
            reconnectLifecycle: action.lifecycle,
            reconnectError: action.error ?? null,
            reconnectRequestId: action.requestId ?? session.reconnectRequestId ?? null,
          },
        },
      };
    }
    case "APPLY_PROVIDER_SESSION": {
      const session = state.sessions[action.sessionId];
      if (!session) return state;
      if (action.authoritative) {
        if (action.agentType === null && action.providerSession === null) {
          if (
            (session.agentType ?? null) === null
            && (session.agentSessionId ?? null) === null
            && sameProviderSession(session.providerSession, null)
          ) {
            return state;
          }
          return {
            ...state,
            sessions: {
              ...state.sessions,
              [action.sessionId]: {
                ...session,
                agentType: null,
                agentSessionId: null,
                providerSession: null,
              },
            },
          };
        }
        const incomingAgent = action.agentType || null;
        const replaced = Boolean(
          session.agentType
          && incomingAgent
          && isAgentReplacement(session.agentType, incomingAgent),
        );
        const nextAgentType = replaced
          ? incomingAgent
          : isIdentityCorrection(session.agentType ?? null, incomingAgent, action.providerSession)
            ? (incomingAgent ?? session.agentType)
            : (session.agentType ?? incomingAgent);
        const nextProviderSession = action.providerSession
          ?? (replaced ? null : (session.providerSession ?? null));
        const nextAgentSessionId = replaced && !action.providerSession ? null : session.agentSessionId;
        if (
          sameProviderSession(session.providerSession, nextProviderSession)
          && (session.agentType ?? null) === (nextAgentType ?? null)
          && session.agentSessionId === nextAgentSessionId
        ) {
          return state;
        }
        return {
          ...state,
          sessions: {
            ...state.sessions,
            [action.sessionId]: {
              ...session,
              providerSession: nextProviderSession,
              ...(nextAgentType !== undefined ? { agentType: nextAgentType } : {}),
              ...(replaced && !action.providerSession ? { agentSessionId: null } : {}),
            },
          },
        };
      }
      if (!action.providerSession) return state;
      // The renderer's own probe is keyed off a screen guess. It may fill in a conversation for
      // the pane's agent, but never one that belongs to a different agent: that would bind the
      // pane to a conversation its agent cannot resume. An engine-hosted pane (`omo` running
      // codex) is the one case where the probed agent legitimately differs from the pane's.
      if (
        session.agentType
        && action.agentType
        && !isEngineAgentType(session.agentType)
        && isAgentReplacement(session.agentType, action.agentType)
        && !isIdentityCorrection(session.agentType, action.agentType, action.providerSession)
      ) {
        return state;
      }
      // The freshest answer wins. Keeping the id already on the session is what pinned a pane to
      // the first conversation it ever ran: `/new` rotates the agent's session id in place, and a
      // pane restored from disk always arrives with the previous id already set.
      const nextAgentType = isIdentityCorrection(session.agentType ?? null, action.agentType ?? null, action.providerSession)
        ? (action.agentType ?? session.agentType)
        : (session.agentType ?? (action.agentType || null));
      if (
        sameProviderSession(session.providerSession, action.providerSession)
        && nextAgentType === session.agentType
      ) {
        return state;
      }
      return {
        ...state,
        sessions: {
          ...state.sessions,
          [action.sessionId]: {
            ...session,
            providerSession: action.providerSession,
            ...(nextAgentType ? { agentType: nextAgentType } : {}),
          },
        },
      };
    }
    case "REBIND_SESSION_BACKEND": {
      const session = state.sessions[action.sessionId];
      if (!session) return state;
      // A changed backend id means the old remote process was replaced: drop agent
      // identity and activity. An unchanged id is a same-process reattach (the daemon
      // restarted around the same PTY); the pane keeps its agent and generation.
      const isSshBackendReplaced = isRemoteWorkspaceId(session.workspaceId) && session.backendSessionId !== action.backendSessionId;
      const isPairedBackendReplaced = isPairedWorkspaceId(session.workspaceId) && session.backendSessionId !== action.backendSessionId;
      const shouldClearAgent =
        action.clearAgent === true ||
        (action.clearAgent === undefined && (isSshBackendReplaced || isPairedBackendReplaced));
      const activityBySessionId = { ...state.activityBySessionId };
      if (shouldClearAgent) delete activityBySessionId[action.sessionId];
      const nextRebind: TerminalSession = {
        ...session,
        backendSessionId: action.backendSessionId,
        processState: "running",
        exitCode: null,
        exitReason: null,
        cwd: action.cwd && isAbsoluteTerminalCwd(action.cwd) ? action.cwd : session.cwd,
        daemonEpoch: action.daemonEpoch ?? null,
        ...(action.incarnation != null ? { incarnation: action.incarnation } : {}),
        ...(action.recoveryKey === null
          ? {}
          : {
              recoveryKey: action.recoveryKey ?? session.recoveryKey ?? formatRecoveryKey({
                kind: isRemoteWorkspaceId(session.workspaceId) ? "ssh" : "local",
                frontendSessionId: action.sessionId,
                backendSessionId: action.backendSessionId,
                expectedIncarnation: action.incarnation ?? session.incarnation ?? null,
              }),
            }),
        ...(action.recoveryToken != null
          ? { recoveryToken: action.recoveryToken }
          : session.recoveryToken != null
            ? { recoveryToken: session.recoveryToken + 1 }
            : {}),
        lastOutputSequence: null,
        lifecycle: action.pendingAttachment ? session.lifecycle : "running",
        reconnectLifecycle: action.pendingAttachment ? "binding" : "idle",
        reconnectError: null,
        backendUnavailableReason: null,
        recoveryState: null,
        reconnectRequestId: action.pendingAttachment ? session.reconnectRequestId : null,
        ...(shouldClearAgent
          ? {
              agentType: null,
              agentSessionId: null,
              providerSession: null,
            }
          : {}),
        ...(isSshBackendReplaced || isPairedBackendReplaced
          ? {
              remoteConnectionState: "connected",
              remoteGeneration: 1,
              remoteFailure: null,
              remoteReplayGap: null,
            }
          : {
              ...(session.remoteConnectionState !== undefined ? { remoteConnectionState: undefined } : {}),
              ...(session.remoteFailure != null ? { remoteFailure: null } : {}),
              ...(session.remoteReplayGap != null ? { remoteReplayGap: null } : {}),
            }),
      };
      if (isSshBackendReplaced || isPairedBackendReplaced) delete nextRebind.remoteAutoRetryPaused;
      // A record of the replaced binding says nothing about the new one.
      if (session.backendSessionId !== action.backendSessionId || action.ownerSessionId) {
        delete nextRebind.ownerSessionId;
        delete nextRebind.continuity;
      }
      if (action.continuity !== undefined) nextRebind.continuity = action.continuity;
      if (action.ownerSessionId) {
        nextRebind.ownerSessionId = action.ownerSessionId;
        nextRebind.continuity = action.continuity ?? null;
        nextRebind.incarnation = action.incarnation ?? null;
        if (action.agentType) nextRebind.agentType = action.agentType;
        if (action.providerSession) nextRebind.providerSession = action.providerSession;
      }
      if (!isStandbyBackendSessionId(action.backendSessionId)) delete nextRebind.lastBackendSessionId;
      return {
        ...state,
        ...(shouldClearAgent ? { activityBySessionId } : {}),
        sessions: {
          ...state.sessions,
          [action.sessionId]: nextRebind,
        },
      };
    }
    case "SESSION_SCREEN_ACTIVITY": {
      // A correction is an identity-only repair, and it has to run before the activity guard below:
      // that guard drops a non-snapshot `idle` report when nothing was working, which is exactly
      // the shape a reloaded pane arrives in (`omo` stored, `maho` reported, nothing running).
      const identityBefore = state.sessions[action.sessionId];
      // The launch arguments still name the conversation the agent left with `/clear` or `/new`.
      const reportedProviderSession = action.stateSource === "launchArgv" && identityBefore?.providerSession
        ? null
        : action.providerSession;
      let nextState = state;
      if (
        identityBefore
        && action.authoritativeIdentity === true
        && isAgentReplacement(identityBefore.agentType ?? null, action.agentType ?? null)
      ) {
        // The daemon settled a different agent for this pane (claude quit, codex started; or the
        // first guess came from the screen and the process proved otherwise). The pane follows the
        // daemon: the old identity and its conversation belong to another program, and keeping
        // them showed the old agent forever and resumed the wrong one on restore. Its activity
        // goes with it.
        const activityBySessionId = { ...state.activityBySessionId };
        delete activityBySessionId[action.sessionId];
        nextState = {
          ...state,
          activityBySessionId,
          sessions: {
            ...state.sessions,
            [action.sessionId]: {
              ...identityBefore,
              agentType: action.agentType as string,
              agentSessionId: null,
              providerSession: action.providerSession ?? null,
            },
          },
        };
      } else if (
        identityBefore
        && isIdentityCorrection(
          identityBefore.agentType ?? null,
          action.agentType ?? null,
          action.providerSession,
        )
      ) {
        nextState = {
          ...state,
          sessions: {
            ...state.sessions,
            [action.sessionId]: {
              ...identityBefore,
              agentType: action.agentType as string,
              ...(reportedProviderSession ? { providerSession: reportedProviderSession } : {}),
            },
          },
        };
      }
      const previous = nextState.activityBySessionId?.[action.sessionId];
      let mappedState: TerminalActivityState;
      if (action.state === "working") {
        if (isSessionBackendDead(nextState, action.sessionId)) return nextState;
        mappedState = "working";
      } else if (action.state === "blocked") {
        if (isSessionBackendDead(nextState, action.sessionId)) return nextState;
        mappedState = "waiting";
      } else if (action.state === "idle") {
        if (!action.isSnapshot && (!previous || (previous.state !== "working" && previous.state !== "waiting"))) {
          // Nothing was running, so the activity is no news, but the conversation can be: an agent
          // that starts at its prompt reports idle first.
          const session = nextState.sessions[action.sessionId];
          if (
            !session
            || !reportedProviderSession
            || sameProviderSession(session.providerSession, reportedProviderSession)
            || isAgentReplacement(session.agentType ?? null, action.agentType ?? null)
          ) return nextState;
          return {
            ...nextState,
            sessions: {
              ...nextState.sessions,
              [action.sessionId]: {
                ...session,
                agentType: session.agentType ?? action.agentType,
                providerSession: reportedProviderSession,
              },
            },
          };
        }
        mappedState = "done";
      } else {
        return nextState;
      }

      // Read through the corrected state: this same report may have corrected the identity above, and
      // the activity record must carry the identity it now holds rather than the label it replaced.
      const authoritativeAgentType = nextState.sessions[action.sessionId]?.agentType ?? null;
      const normalizedManifestId = action.manifestId?.trim().toLowerCase();
      const isSupportedManifest = Boolean(normalizedManifestId && resolveAgentLogo(normalizedManifestId));
      const prevActivity = previous as WorkspaceTerminalActivity | undefined;
      const agentType = authoritativeAgentType
        ? authoritativeAgentType
        : isSupportedManifest
          ? normalizedManifestId
          : prevActivity?.agentType;
      const isAgent = authoritativeAgentType ? true : isSupportedManifest ? true : (prevActivity?.isAgent ?? false);
      const agentSource = authoritativeAgentType
        ? prevActivity?.agentSource
        : isSupportedManifest
          ? "screen"
          : prevActivity?.agentSource;

      const activity: WorkspaceTerminalActivity = {
        state: mappedState,
        title: previous?.title ?? "",
        isAgent,
        agentType,
        source: "screen",
        agentSource,
        ...(action.detail ? { detail: action.detail } : {}),
        ...(mappedState === "done" && action.outcome ? { outcome: action.outcome } : {}),
        ...(mappedState === "waiting" && action.kind ? { kind: action.kind } : {}),
        ...(action.isSnapshot && mappedState !== "working"
          ? { seen: true, notificationSuppressed: true }
          : {}),
      };
      nextState = applySessionActivity(nextState, action.tabId, action.sessionId, activity, action.observed);
      const session = nextState.sessions[action.sessionId];
      if (!session) return nextState;

      const updatedProviderSession = reportedProviderSession ?? session.providerSession;
      const isAuthoritative = Boolean(agentType && canCaptureAuthoritativeProviderSession(agentType));
      const hasProviderSession = Boolean(updatedProviderSession);
      const shouldAdoptAgentType = Boolean(session.agentType || !isAuthoritative || hasProviderSession);
      const updatedAgentType = shouldAdoptAgentType ? (session.agentType ?? (agentType || null)) : session.agentType;

      if (
        updatedAgentType === session.agentType
        && sameProviderSession(session.providerSession, updatedProviderSession)
      ) {
        return nextState;
      }

      return {
        ...nextState,
        sessions: {
          ...nextState.sessions,
          [action.sessionId]: {
            ...session,
            ...(updatedAgentType ? { agentType: updatedAgentType } : {}),
            ...(updatedProviderSession ? { providerSession: updatedProviderSession } : {}),
          },
        },
      };
    }
    case "MARK_SESSION_ACTIVITY_SEEN": {
      const activity = state.activityBySessionId?.[action.sessionId];
      const isAcknowledgeable = Boolean(
        activity &&
          (activity.state === "done" ||
            activity.state === "waiting" ||
            activity.failed === true ||
            activity.outcome === "error"),
      );
      const needsLastSeenAdvance = Boolean(
        activity &&
          activity.completedAtMs != null &&
          (activity.lastSeenAtMs == null || activity.lastSeenAtMs < activity.completedAtMs),
      );
      if (!activity || !isAcknowledgeable || (activity.seen === true && !needsLastSeenAdvance)) return state;
      const lastSeenAtMs = Math.max(Date.now(), activity.completedAtMs ?? 0, activity.lastSeenAtMs ?? 0);
      return {
        ...state,
        activityBySessionId: {
          ...state.activityBySessionId,
          [action.sessionId]: { ...activity, seen: true, lastSeenAtMs },
        },
      };
    }
    case "RESET_AGENT_STATE": {
      let nextState = state;
      const attentionEpisodeAtBySession = { ...state.attentionEpisodeAtBySession };
      delete attentionEpisodeAtBySession[action.sessionId];
      nextState = { ...nextState, attentionEpisodeAtBySession };
      if (state.activityBySessionId?.[action.sessionId]) {
        const activityBySessionId = { ...(nextState.activityBySessionId ?? {}) };
        delete activityBySessionId[action.sessionId];
        nextState = { ...nextState, activityBySessionId };
      }
      return nextState;
    }
    case "SESSION_TITLE_ACTIVITY": {
      const previous = state.activityBySessionId?.[action.sessionId];
      const prevActivity = previous as WorkspaceTerminalActivity | undefined;
      const isScreenSource = previous?.source === "screen";
      const isScreenAgent = isScreenSource && prevActivity?.agentSource === "screen";

      if (isBareAgentTitle(action.title)) {
        if (isScreenSource) {
          const parsed = parseAgentTitle(action.title);
          const normalizedTitle = normalizeTerminalTitle(action.title);
          const isAgent = parsed?.isAgent ? true : (isScreenAgent ? (previous.isAgent ?? false) : false);
          const agentType = parsed?.isAgent ? parsed.agentType : (isScreenAgent ? previous.agentType : undefined);
          const agentSource = parsed?.isAgent ? "title" : (isScreenAgent ? "screen" : undefined);
          const activity: WorkspaceTerminalActivity = {
            state: previous.state,
            title: formatTabLabelFromTitle(action.title, normalizedTitle),
            isAgent,
            agentType,
            source: "screen",
            agentSource,
          };
          return applySessionActivity(state, action.tabId, action.sessionId, activity, action.observed);
        }
        if (!previous) return state;
        const activityBySessionId = { ...(state.activityBySessionId ?? {}) };
        delete activityBySessionId[action.sessionId];
        return { ...state, activityBySessionId };
      }

      const parsed = parseAgentTitle(action.title);
      const classified = classifyTerminalTitleActivity(action.title);

      if (!classified && !previous) {
        return state;
      }

      // A shell prompt repainting the title (cwd, `zsh`, …) is not evidence that the agent
      // stopped: agents leave the title alone while a turn runs. Only drop the entry once the
      // run has actually settled, so an in-flight state survives the repaint the same way a
      // screen-derived one already does. The stale brand is still dropped below.
      const inFlight = previous?.state === "working" || previous?.state === "waiting";

      if (!classified && !parsed?.isAgent && !isScreenSource && !inFlight) {
        if (!previous) return state;
        const activityBySessionId = { ...(state.activityBySessionId ?? {}) };
        delete activityBySessionId[action.sessionId];
        return { ...state, activityBySessionId };
      }

      const normalizedTitle = normalizeTerminalTitle(action.title);
      const isAgent = parsed?.isAgent
        ? true
        : isScreenAgent && inFlight
          ? (previous?.isAgent ?? false)
          : false;
      const agentType = parsed?.isAgent
        ? parsed.agentType
        : isScreenAgent && inFlight
          ? previous?.agentType
          : undefined;
      const agentSource = parsed?.isAgent
        ? "title"
        : isScreenAgent && inFlight
          ? "screen"
          : undefined;

      const activity: WorkspaceTerminalActivity = {
        state: isScreenSource ? previous.state : (classified ?? previous!.state),
        title: formatTabLabelFromTitle(action.title, normalizedTitle),
        isAgent,
        agentType,
        source: isScreenSource ? "screen" : (previous?.source ?? "title"),
        agentSource,
      };
      // A title is decoded from terminal output, which can still arrive after the PTY is gone.
      // Such a late frame must never raise a dead pane back to working/waiting; the label still
      // applies, so only the in-flight claim is downgraded to the settled state.
      const claimsInFlight = activity.state === "working" || activity.state === "waiting";
      const guarded: WorkspaceTerminalActivity =
        claimsInFlight && isSessionBackendDead(state, action.sessionId)
          ? { ...activity, state: "done" }
          : activity;
      return applySessionActivity(state, action.tabId, action.sessionId, guarded, action.observed);
    }
  }
}

/**
 * Marks the active leaf's completion in the given tab as seen.
 *
 * Opening a tab is how the user reads its completion, so the green dot must go out — the same way
 * activating a tab already clears its unread flag. The entries are kept so the tab retains its agent
 * brand icon; only the attention signal is consumed.
 */
function acknowledgeTabCompletions(state: WorkspaceState, tabId: string): WorkspaceState {
  const activityBySessionId = state.activityBySessionId ?? {};
  let changed = false;
  const next = { ...activityBySessionId };

  // In a split tab only the focused leaf's session is actually read by the user;
  // background panes keep their unseen completion so their attention frame survives.
  const tabLayout = state.layout.layoutsByTabId?.[tabId];
  const activeLeafId = tabLayout?.activeLeafId;
  const activeSessionId = activeLeafId ? tabLayout.sessionIdsByLeafId[activeLeafId] : null;

  for (const sessionId of getTabSessionIds(state, tabId)) {
    const activity = activityBySessionId[sessionId];
    const isAcknowledgeable = Boolean(
      activity &&
        (activity.state === "done" || activity.state === "waiting" || activity.failed === true || activity.outcome === "error"),
    );
    const needsLastSeenAdvance = Boolean(
      activity &&
        activity.completedAtMs != null &&
        (activity.lastSeenAtMs == null || activity.lastSeenAtMs < activity.completedAtMs),
    );
    if (!activity || !isAcknowledgeable || (activity.seen && !needsLastSeenAdvance)) continue;
    if (tabLayout && tabLayout.root.type === "split" && sessionId !== activeSessionId) {
      continue;
    }
    const lastSeenAtMs = Math.max(Date.now(), activity.completedAtMs ?? 0, activity.lastSeenAtMs ?? 0);
    next[sessionId] = { ...activity, seen: true, lastSeenAtMs };
    changed = true;
  }

  return changed ? { ...state, activityBySessionId: next } : state;
}

function isTabVisible(state: WorkspaceState, tabId: string): boolean {
  if (state.layout.activeTabId === tabId) return true;
  if (state.layout.tabGroups) {
    for (const group of Object.values(state.layout.tabGroups)) {
      if (group.activeTabId === tabId) return true;
    }
  }
  return false;
}

/** Whether a pane of this session is on screen: in a visible tab and not covered by a zoomed pane. */
export function isSessionShown(state: WorkspaceState, sessionId: string): boolean {
  return state.layout.tabs.some((tab) => {
    if (!isTerminalTab(tab) || !isTabVisible(state, tab.id)) return false;
    const panes = state.layout.layoutsByTabId?.[tab.id];
    if (!panes) return tab.sessionId === sessionId;
    return panes.expandedLeafId
      ? panes.sessionIdsByLeafId[panes.expandedLeafId] === sessionId
      : Object.values(panes.sessionIdsByLeafId).includes(sessionId);
  });
}

/**
 * Whether the user is genuinely looking at THIS session right now: its tab is
 * visible and, in a split tab, its leaf is the active one. A background split
 * pane must never be treated as observed just because its tab is frontmost.
 */
function isSessionActivelyObserved(state: WorkspaceState, tabId: string, sessionId: string): boolean {
  if (!isTabVisible(state, tabId)) return false;
  const tabLayout = state.layout.layoutsByTabId?.[tabId];
  if (tabLayout && tabLayout.root.type === "split") {
    const leafId = Object.entries(tabLayout.sessionIdsByLeafId).find(([_, sId]) => sId === sessionId)?.[0];
    return Boolean(leafId && leafId === tabLayout.activeLeafId);
  }
  return true;
}

/** The last session of an SSH pane while its machine is asked what became of it; null otherwise. */
function askedLastSession(session: TerminalSession | undefined): string | null {
  if (!session || !isRemoteWorkspaceId(session.workspaceId) || session.backendSessionId !== null) return null;
  const { recoveryState } = session;
  return recoveryState?.phase === "recovering" && recoveryState.reason === LAST_SESSION_ASKED
    ? session.lastBackendSessionId ?? null
    : null;
}

/**
 * Settles any in-flight work claim of sessions whose backend process is known to be gone.
 *
 * A `working`/`waiting` entry is a claim that something is running right now. Once the PTY that
 * produced it is dead, no further screen or title event can ever arrive to retire it, so leaving
 * the claim in place makes tabs, worktree rows and the sidebar spin forever.
 */
function settleActivityForDeadSessions(state: WorkspaceState, sessionIds: Iterable<string>): WorkspaceState {
  let nextState = state;
  for (const sessionId of sessionIds) {
    const current = nextState.activityBySessionId?.[sessionId];
    if (!current || current.state === "done") continue;
    const tabId = findTabIdForSession(nextState, sessionId);
    if (!tabId) continue;
    nextState = applySessionActivity(nextState, tabId, sessionId, { ...current, state: "done" });
  }
  return nextState;
}

/**
 * The local standby shape for a remote pane whose backend is confirmed gone. With the owner's record
 * of its end the pane stays owned, so no client resumes it; without one it is lost and resumable.
 */
function remoteSessionGone(
  session: TerminalSession,
  failure: TerminalSession["remoteFailure"],
  endRecorded = false,
): TerminalSession {
  const gone: TerminalSession = {
    ...session,
    backendSessionId: createStandbyBackendSessionId(session.id),
    processState: "standby",
    lifecycle: "exited",
    exitCode: null,
    exitReason: null,
    reconnectLifecycle: "idle",
    reconnectError: null,
    reconnectRequestId: null,
    remoteConnectionState: undefined,
    remoteGeneration: null,
    remoteFailure: failure ?? null,
    remoteReplayGap: null,
    lastOutputSequence: null,
    recoveryState: null,
    // A lost pane is no longer the owner's to restore.
    continuity: null,
    backendUnavailableReason: REMOTE_SESSION_GONE_REASON,
  };
  if (!endRecorded) return gone;
  // The id stays: a standby id reads as a resumable loss once the workspace is saved and reloaded.
  return {
    ...gone,
    backendSessionId: session.backendSessionId,
    remoteConnectionState: "disconnected",
    // Why it was refused, such as another device controlling it, no longer matters.
    remoteFailure: null,
    continuity: { state: "none", owned: true, reason: OWNER_ENDED_REASON },
    backendUnavailableReason: null,
  };
}

/**
 * Transport fields a session must drop once its PTY is confirmed gone.
 *
 * `remoteConnectionState` describes a live binding that may come back (`disconnected` invites a
 * reattach); once the backend id is cleared there is nothing left to reattach to, so keeping it
 * leaves an exited pane advertising a recoverable outage. `running` likewise cannot outlive the
 * process; hibernated and suspended are deliberate user states and stay as they are.
 */
function clearedTransportState(session: TerminalSession): Partial<TerminalSession> {
  return {
    remoteConnectionState: undefined,
    remoteGeneration: null,
    remoteFailure: null,
    remoteReplayGap: null,
    ...(session.processState === "running" ? { processState: "standby" as const } : {}),
  };
}

/** Real backend id to publish after the pane exits. A standby id is never retained. */
function retainedLastBackendSessionId(session: TerminalSession): { lastBackendSessionId: string } | Record<string, never> {
  const prior = session.backendSessionId;
  const retained = prior && !isStandbyBackendSessionId(prior)
    ? prior
    : session.lastBackendSessionId && !isStandbyBackendSessionId(session.lastBackendSessionId)
      ? session.lastBackendSessionId
      : undefined;
  return retained ? { lastBackendSessionId: retained } : {};
}

/**
 * A session whose backend is gone cannot be producing live agent output.
 *
 * Screen-state reports are decoded from terminal output, which the daemon stream pump can deliver
 * slightly after the exit event. Accepting such a late `working`/`blocked` would light a spinner
 * for a dead PTY that nothing will ever turn off.
 */
export function isSessionBackendDead(state: WorkspaceState, sessionId: string): boolean {
  const session = state.sessions[sessionId];
  if (!session) return false;
  return session.backendSessionId === null || session.lifecycle === "exited" || session.lifecycle === "failed";
}

/** Compatibility hooks: attention no longer depends on volatile engagement clocks. */
export function markSessionEngagementForAttention(_sessionId: string): void {}
export function resetAttentionEngagementClocksForTests(): void {}

function applySessionActivity(
  state: WorkspaceState,
  tabId: string,
  sessionId: string,
  activity: TerminalActivity,
  observed = true,
): WorkspaceState {
  const previous = state.activityBySessionId?.[sessionId];
  if (
    previous &&
    previous.state === activity.state &&
    previous.title === activity.title &&
    previous.isAgent === activity.isAgent &&
    previous.agentType === activity.agentType &&
    previous.source === activity.source &&
    previous.agentSource === activity.agentSource &&
    previous.seen === activity.seen &&
    previous.notificationSuppressed === activity.notificationSuppressed &&
    previous.outcome === activity.outcome &&
    previous.kind === activity.kind
  ) {
    return state;
  }

  const isAttentionState = activity.state === "done" || activity.state === "waiting";
  const wasAttentionState = previous?.state === "done" || previous?.state === "waiting";
  // Acknowledge carry-over only applies within the same attention state (e.g. metadata/title
  // refresh while already seen). Transitions between distinct attention states (done -> waiting,
  // waiting -> done) require fresh attention notice.
  const isSameAttentionState = isAttentionState && wasAttentionState && previous?.state === activity.state;
  // An app-initiated auto-resume fabricates a working->idle->done blip when the agent merely
  // lands back at its prompt; that first attention is noise, not a request for the user.
  // The blip lands within seconds of the reconnect, while a genuine first completion needs
  // a user round-trip — so a stale suppression (e.g. the resume raced a bare idle before any
  // real work) must not eat real completions minutes later.
  const suppressionArmedAt = state.attentionSuppressions?.[sessionId];
  const rawSuppressionAgeMs =
    suppressionArmedAt === true
      ? 0
      : typeof suppressionArmedAt === "number"
        ? Date.now() - suppressionArmedAt
        : null;
  // A future-dated arm (clock adjustment) must never extend suppression: treat it as expired.
  const suppressionAgeMs = rawSuppressionAgeMs !== null && rawSuppressionAgeMs < 0 ? Number.POSITIVE_INFINITY : rawSuppressionAgeMs;
  const suppression =
    suppressionAgeMs !== null &&
    suppressionAgeMs <= ATTENTION_SUPPRESSION_WINDOW_MS &&
    isAttentionState;
  const hasSuppressionFlag = suppressionAgeMs !== null;
  const freshAttentionEpisode = isAttentionState && (!wasAttentionState || previous?.state !== activity.state);
  const acknowledged =
    isAttentionState &&
    (activity.seen === true ||
      (isSameAttentionState && previous?.seen === true) ||
      suppression ||
      (observed && isSessionActivelyObserved(state, tabId, sessionId)));
  const stored: TerminalActivity = {
    ...activity,
    ...(freshAttentionEpisode ? { episodeAtMs: Date.now() } : previous?.episodeAtMs !== undefined ? { episodeAtMs: previous.episodeAtMs } : {}),
    ...(isAttentionState ? { seen: acknowledged } : {}),
    ...(isAttentionState
      ? {
          notificationSuppressed:
            activity.notificationSuppressed === true ||
            suppression ||
            (isSameAttentionState && previous?.notificationSuppressed === true),
        }
      : {}),
  };

  // The flag is consumed by the first attention transition either way: an effective
  // suppression eats the resume blip, an expired one lets the genuine completion through.
  return {
    ...state,
    ...(freshAttentionEpisode && activity.notificationSuppressed !== true
      ? { attentionEpisodeAtBySession: { ...state.attentionEpisodeAtBySession, [sessionId]: Date.now() } }
      : {}),
    activityBySessionId: { ...(state.activityBySessionId ?? {}), [sessionId]: stored },
    ...(hasSuppressionFlag && isAttentionState
      ? {
          attentionSuppressions: Object.fromEntries(
            Object.entries(state.attentionSuppressions ?? {}).filter(([id]) => id !== sessionId),
          ),
        }
      : {}),
  };
}

export function getAllTabs(state: WorkspaceState): WorkspaceTab[] {
  return [...state.layout.tabs, ...Object.values(state.worktreeLayouts ?? {}).flatMap((l) => l.tabs)];
}

/**
 * Looks a tab up across the active layout and every worktree layout. Close-guard callers must
 * use this rather than `state.layout.tabs`, which only holds the groups of the active worktree.
 */
export function getTabById(state: WorkspaceState, tabId: string): WorkspaceTab | undefined {
  return getAllTabs(state).find((tab) => tab.id === tabId);
}

/**
 * The pane layout that owns `tabId`, whichever worktree group it belongs to.
 */
export function getTabLayoutById(state: WorkspaceState, tabId: string): TabPaneLayout | undefined {
  const active = state.layout.layoutsByTabId?.[tabId];
  if (active) return active;
  for (const layout of Object.values(state.worktreeLayouts ?? {})) {
    const tabLayout = layout.layoutsByTabId?.[tabId];
    if (tabLayout) return tabLayout;
  }
  return undefined;
}

function getTabSessionIdsForLayout(layout: LayoutState, tabId: string): Set<string> {
  const tab = layout.tabs.find((candidate) => candidate.id === tabId);
  if (!tab) return new Set<string>();
  const tabLayout = layout.layoutsByTabId?.[tabId];
  const sessionIds = new Set<string>(Object.values(tabLayout?.sessionIdsByLeafId ?? {}));
  // A terminal pane can live inside a browser/file/changes/remoteDesktop tab after a mixed split;
  // those tabs have no primary session, so only the pane tree names their sessions.
  if (isTerminalTab(tab)) sessionIds.add(tab.sessionId);
  sessionIds.delete("");
  return sessionIds;
}

type TabSessionIdsIndexCacheEntry = {
  readonly worktreeLayouts: WorkspaceState["worktreeLayouts"];
  readonly index: Map<string, readonly string[]>;
};

const tabSessionIdsIndexCache = new WeakMap<LayoutState, TabSessionIdsIndexCacheEntry>();

function getTabSessionIdsIndex(state: WorkspaceState): Map<string, readonly string[]> {
  const cached = tabSessionIdsIndexCache.get(state.layout);
  if (cached && cached.worktreeLayouts === state.worktreeLayouts) {
    return cached.index;
  }
  const index = new Map<string, readonly string[]>();
  const addLayout = (layout: LayoutState | undefined) => {
    if (!layout) return;
    for (const tab of layout.tabs) {
      if (index.has(tab.id)) continue;
      const tabLayout = layout.layoutsByTabId?.[tab.id];
      const sessionIds = new Set<string>(Object.values(tabLayout?.sessionIdsByLeafId ?? {}));
      // A terminal pane can live inside a browser/file/changes/remoteDesktop tab after a mixed split;
      // those tabs have no primary session, so only the pane tree names their sessions.
      if (isTerminalTab(tab)) sessionIds.add(tab.sessionId);
      sessionIds.delete("");
      index.set(tab.id, [...sessionIds]);
    }
  };
  addLayout(state.layout);
  if (state.worktreeLayouts) {
    for (const layout of Object.values(state.worktreeLayouts)) {
      if (layout !== state.layout) addLayout(layout);
    }
  }
  tabSessionIdsIndexCache.set(state.layout, {
    worktreeLayouts: state.worktreeLayouts,
    index,
  });
  return index;
}

export function getTabSessionIds(state: WorkspaceState, tabId: string): Set<string> {
  return new Set<string>(getTabSessionIdsIndex(state).get(tabId) ?? []);
}

/**
 * Visits each `(tab, sessionId)` pair across `state.layout` and every parked worktree layout
 * in O(T) without re-scanning all layouts per tab. Returning `false` from `fn` stops early.
 */
function forEachTabSession(
  state: WorkspaceState,
  fn: (tab: WorkspaceTab, sessionId: string) => boolean | void,
): void {
  const layouts: LayoutState[] = state.worktreeLayouts
    ? [state.layout, ...Object.values(state.worktreeLayouts)]
    : [state.layout];
  const seenTabIds = layouts.length > 1 ? new Set<string>() : null;
  for (const layout of layouts) {
    const layoutsByTabId = layout.layoutsByTabId;
    for (const tab of layout.tabs) {
      if (seenTabIds) {
        if (seenTabIds.has(tab.id)) continue;
        seenTabIds.add(tab.id);
      }
      const tabLayout = layoutsByTabId?.[tab.id];
      const byLeaf = tabLayout?.sessionIdsByLeafId;
      let primaryEmitted = false;
      const primaryId = isTerminalTab(tab) && tab.sessionId ? tab.sessionId : null;
      if (byLeaf) {
        let seenInTab: Set<string> | null = null;
        for (const leafKey in byLeaf) {
          const sid = byLeaf[leafKey];
          if (!sid) continue;
          if (seenInTab) {
            if (seenInTab.has(sid)) continue;
            seenInTab.add(sid);
          } else {
            seenInTab = new Set([sid]);
          }
          if (sid === primaryId) primaryEmitted = true;
          if (fn(tab, sid) === false) return;
        }
      }
      if (primaryId && !primaryEmitted) {
        if (fn(tab, primaryId) === false) return;
      }
    }
  }
}

function isSessionReferencedOutsideTab(state: WorkspaceState, sessionId: string, tabId: string): boolean {
  let found = false;
  forEachTabSession(state, (tab, sid) => {
    if (tab.id !== tabId && sid === sessionId) {
      found = true;
      return false;
    }
  });
  return found;
}

function isSessionReferenced(state: WorkspaceState, sessionId: string): boolean {
  let found = false;
  forEachTabSession(state, (_tab, sid) => {
    if (sid === sessionId) {
      found = true;
      return false;
    }
  });
  return found;
}

/** The leaves of `tabId`'s pane tree that show `browserId`. */
function browserLeafIdsForTab(layout: LayoutState, tabId: string, browserId: string): string[] {
  const tabLayout = layout.layoutsByTabId[tabId];
  if (!tabLayout) return [];
  return collectLeafIds(tabLayout.root).filter((leafId) => {
    const content = tabLayout.contentsByLeafId?.[leafId];
    return content?.kind === "browser" && (content.browser?.browserId ?? content.browserId) === browserId;
  });
}

/** Applies `update` to whichever layout (on screen or parked) holds `tabId`. */
function updateLayoutHoldingTab(
  state: WorkspaceState,
  tabId: string,
  update: (layout: LayoutState) => LayoutState,
): WorkspaceState {
  if (state.layout.tabs.some((tab) => tab.id === tabId)) return { ...state, layout: update(state.layout) };
  const entry = Object.entries(state.worktreeLayouts ?? {}).find(([, layout]) => layout.tabs.some((tab) => tab.id === tabId));
  if (!entry) return state;
  return { ...state, worktreeLayouts: { ...state.worktreeLayouts, [entry[0]]: update(entry[1]) } };
}

/**
 * A browser tab whose own session is gone but which still holds other panes becomes a tab of a
 * surviving pane, so nothing keeps naming the dead browser id: the focused pane when it has a tab
 * type, else a terminal pane, else any other typed pane. A `dag` pane has no tab type, so a tab
 * left with only those keeps its shell with the browser id cleared, which restore skips.
 */
function retypeTabToSurvivingPane(layout: LayoutState, tabId: string): LayoutState {
  const tabLayout = layout.layoutsByTabId[tabId];
  const tab = layout.tabs.find((candidate) => candidate.id === tabId);
  if (!tabLayout || !tab) return layout;
  const leafIds = collectLeafIds(tabLayout.root);
  const typedTabForLeaf = (leafId: string) => {
    const sessionId = tabLayout.sessionIdsByLeafId[leafId] ?? "";
    // Absent content is a terminal pane: layouts saved before panes carried content only name sessions.
    const content = tabLayout.contentsByLeafId?.[leafId] ?? (sessionId ? createTerminalPaneContent(sessionId) : undefined);
    return { content, tab: createTabForPaneContent(tab.id, tab.label, content, sessionId, { pinned: tab.pinned }) };
  };
  const candidates = leafIds.map(typedTabForLeaf);
  const focused = tabLayout.activeLeafId ? candidates[leafIds.indexOf(tabLayout.activeLeafId)] : undefined;
  const retyped = focused?.tab
    ?? candidates.find((candidate) => candidate.content?.kind === "terminal" && candidate.tab)?.tab
    ?? candidates.find((candidate) => candidate.tab)?.tab
    ?? (tab.kind === "browser" ? { ...tab, browserId: "" } : null);
  if (!retyped) return layout;
  return { ...layout, tabs: layout.tabs.map((candidate) => (candidate.id === tabId ? retyped : candidate)) };
}

function getBrowserIdForTab(layout: LayoutState, tabId: string, paneBrowserId?: string): string | undefined {
  const tab = layout.tabs.find((candidate) => candidate.id === tabId);
  if (!tab) return undefined;
  if (paneBrowserId === undefined) return tab.kind === "browser" ? tab.browserId : undefined;
  if (tab.kind === "browser" && tab.browserId === paneBrowserId) return paneBrowserId;
  const contents = layout.layoutsByTabId[tabId]?.contentsByLeafId ?? {};
  return Object.values(contents).some(
    (content) => content.kind === "browser" && (content.browser?.browserId ?? content.browserId) === paneBrowserId,
  ) ? paneBrowserId : undefined;
}

/**
 * Every browser a tab renders: its own id when the tab itself is a browser, plus every browser
 * pane leaf in its pane tree. Deduped, so a browser that is both the tab and a pane leaf closes
 * its webview exactly once.
 */
function collectBrowserIdsForTab(state: WorkspaceState, tabId: string): Set<string> {
  const browserIds = new Set<string>();
  for (const layout of [state.layout, ...Object.values(state.worktreeLayouts ?? {})]) {
    const tab = layout.tabs.find((candidate) => candidate.id === tabId);
    if (!tab) continue;
    if (tab.kind === "browser" && tab.browserId) browserIds.add(tab.browserId);
    for (const content of Object.values(layout.layoutsByTabId?.[tabId]?.contentsByLeafId ?? {})) {
      if (content.kind !== "browser") continue;
      const browserId = content.browser?.browserId ?? content.browserId ?? "";
      if (browserId) browserIds.add(browserId);
    }
  }
  return browserIds;
}

function isBrowserIdReferenced(state: WorkspaceState, browserId: string): boolean {
  if (!browserId) return false;
  const layouts = [state.layout, ...Object.values(state.worktreeLayouts ?? {})];
  return layouts.some((layout) => {
    if (layout.tabs.some((tab) => tab.kind === "browser" && tab.browserId === browserId)) return true;
    return Object.values(layout.layoutsByTabId ?? {}).some((tabLayout) =>
      Object.values(tabLayout.contentsByLeafId ?? {}).some(
        (content) =>
          content.kind === "browser" &&
          (content.browser?.browserId ?? content.browserId ?? "") === browserId,
      ),
    );
  });
}

/** The profile of the layout entry showing `browserId`, or null when no layout shows it. */
function browserProfileForBrowserId(state: WorkspaceState, browserId: string): { profileId: string | undefined } | null {
  if (!browserId) return null;
  for (const layout of [state.layout, ...Object.values(state.worktreeLayouts ?? {})]) {
    for (const tab of layout.tabs) {
      if (tab.kind === "browser" && tab.browserId === browserId) return { profileId: tab.profileId };
    }
    for (const tabLayout of Object.values(layout.layoutsByTabId ?? {})) {
      for (const content of Object.values(tabLayout.contentsByLeafId ?? {})) {
        if (content.kind !== "browser") continue;
        const browser = content.browser ?? content;
        if ((browser.browserId ?? "") === browserId) return { profileId: browser.profileId };
      }
    }
  }
  return null;
}

function getDisposableSessionsForTab(state: WorkspaceState, tabId: string): TerminalSession[] {
  const result: TerminalSession[] = [];
  const seenBackends = new Set<string>();
  for (const sessionId of getTabSessionIds(state, tabId)) {
    const session = state.sessions[sessionId];
    if (!session) continue;
    const key = session.backendSessionId ?? session.id;
    if (seenBackends.has(key)) continue;
    seenBackends.add(key);
    result.push(session);
  }
  return result;
}

/**
 * A backend session is "live" when a close would destroy something the user can still
 * return to: a real daemon PTY (not a standby placeholder) that has not already exited.
 */
export function isLiveBackendSession(session: TerminalSession): boolean {
  if (!session.backendSessionId) return false;
  if (isStandbyBackendSessionId(session.backendSessionId)) return false;
  if (session.lifecycle === "exited" || session.lifecycle === "failed") return false;
  return true;
}

/**
 * Sessions that closing `tabId` would tear down and that are still live. This is the set the
 * close guard prompts for; it is deliberately narrower than every session the tab owns, so a
 * tab whose PTYs already exited closes without a prompt.
 */
export function getLiveSessionsForTab(state: WorkspaceState, tabId: string): TerminalSession[] {
  const tab = getAllTabs(state).find((candidate) => candidate.id === tabId);
  if (!tab) return [];
  return getDisposableSessionsForTab(state, tabId).filter(isLiveBackendSession);
}

/** Every session the given tabs show: closing them ends each one, wherever else it is shown. */
export function getSessionsForTabs(state: WorkspaceState, tabIds: readonly string[]): TerminalSession[] {
  if (tabIds.length === 0) return [];
  const closing = new Set(tabIds);
  const closingSessions = new Set<string>();
  forEachTabSession(state, (tab, sessionId) => {
    if (closing.has(tab.id)) closingSessions.add(sessionId);
  });
  const result: TerminalSession[] = [];
  for (const sessionId of closingSessions) {
    const session = state.sessions[sessionId];
    if (session) result.push(session);
  }
  return result;
}

/**
 * Sessions that closing one leaf of a split `tabId` would tear down and that are still live.
 * A single-leaf tab delegates to the whole-tab rule because closing that leaf closes the tab.
 */
export function getLiveSessionsForPane(state: WorkspaceState, tabId: string, leafId: string): TerminalSession[] {
  const tabLayout = getTabLayoutById(state, tabId);
  if (!tabLayout) return [];
  if (tabLayout.root.type === "leaf") return getLiveSessionsForTab(state, tabId);
  const sessionId = tabLayout.sessionIdsByLeafId?.[leafId];
  if (!sessionId) return [];
  const session = state.sessions[sessionId];
  if (!session || !isLiveBackendSession(session)) return [];
  return [session];
}

export type CloseBatchMode = "others" | "left" | "right";

/**
 * Sessions that closing every tab in `tabIds` together would tear down, and that are still live.
 *
 * Per-tab `getLiveSessionsForTab` is the wrong input for a batch: a session shared by two tabs
 * inside the batch is "referenced outside" each single tab, so it would be skipped even though
 * the batch destroys it. Reference outside the whole batch is what matters here.
 */
export function getLiveSessionsForTabs(state: WorkspaceState, tabIds: readonly string[]): TerminalSession[] {
  const result: TerminalSession[] = [];
  const seenBackends = new Set<string>();
  for (const session of getSessionsForTabs(state, tabIds)) {
    if (!isLiveBackendSession(session)) continue;
    const key = session.backendSessionId ?? session.id;
    if (seenBackends.has(key)) continue;
    seenBackends.add(key);
    result.push(session);
  }
  return result;
}

/**
 * Tab ids `closeOtherTabs`/`closeTabsToLeft`/`closeTabsToRight` would close for `tabId`,
 * in the same order the store closes them. Shared so the close guard assesses exactly the
 * batch the store is about to execute.
 */
export function getCloseBatchTabIds(state: WorkspaceState, tabId: string, mode: CloseBatchMode): string[] {
  const group = getGroupForTab(state.layout, tabId);
  const tabs = group ? getTabsForGroup(state.layout, group.id) : [];
  if (mode === "others") return tabs.filter((tab) => tab.id !== tabId && !tab.pinned).map((tab) => tab.id);
  const index = tabs.findIndex((tab) => tab.id === tabId);
  if (index < 0) return [];
  const slice = mode === "right" ? tabs.slice(index + 1) : tabs.slice(0, index);
  return slice.filter((tab) => !tab.pinned).map((tab) => tab.id);
}

export { canonicalWorktreeKey };

function findWorktreeLayoutEntry(layouts: Record<string, LayoutState>, path: string): [string, LayoutState] | undefined {
  const key = canonicalWorktreeKey(path);
  return Object.entries(layouts).find(([storedPath]) => canonicalWorktreeKey(storedPath) === key);
}

/**
 * Drops the parked copy of the worktree on screen. Layout sync writes one, local edits do not
 * refresh it, and leaving the worktree parks the live layout again: closing panes by what the copy
 * shows would close a tab whose other panes are alive on screen.
 */
function withoutActiveWorktreeCopy(state: WorkspaceState): WorkspaceState {
  const copy = state.activeWorktreePath
    ? findWorktreeLayoutEntry(state.worktreeLayouts ?? {}, state.activeWorktreePath)
    : undefined;
  if (!copy) return state;
  const worktreeLayouts = { ...state.worktreeLayouts };
  delete worktreeLayouts[copy[0]];
  return { ...state, worktreeLayouts };
}

function sessionWorktreePath(session: TerminalSession | undefined): string {
  return session?.worktreePath ?? session?.cwd ?? "";
}

function getTabWorktreePath(state: WorkspaceState, tabId: string): string | null {
  for (const sessionId of getTabSessionIds(state, tabId)) {
    const path = sessionWorktreePath(state.sessions[sessionId]);
    if (path) return path;
  }
  for (const tab of getAllTabs(state)) {
    if (tab.id === tabId && tab.kind === "browser") {
      return tab.worktreePath ?? null;
    }
  }
  return null;
}

export function findTabIdForSession(state: WorkspaceState, sessionId: string): string | null {
  let found: string | null = null;
  forEachTabSession(state, (tab, sid) => {
    if (sid === sessionId) {
      found = tab.id;
      return false;
    }
  });
  return found;
}

/**
 * Resolve the exact tab + leaf that renders a session, requiring membership in the current pane
 * tree root: a stale `sessionIdsByLeafId` entry for a removed leaf, or a primary `tab.sessionId`
 * that the root no longer contains, does NOT match. Only a legacy tab with no pane layout falls
 * back to its primary session id. Returns the owning worktree path (or null for the active
 * layout) alongside the tab/leaf.
 */
function locateSessionLeaf(
  layout: LayoutState,
  sessionId: string,
): { tabId: string; leafId: string | null } | null {
  for (const tab of layout.tabs) {
    const tabLayout = layout.layoutsByTabId?.[tab.id];
    if (tabLayout) {
      for (const leafId of collectLeafIds(tabLayout.root)) {
        if (tabLayout.sessionIdsByLeafId[leafId] === sessionId) return { tabId: tab.id, leafId };
      }
      // A tab that has a pane layout but no matching live leaf is not a match, even if its
      // legacy primary sessionId still points at the removed session.
      continue;
    }
    if (isTerminalTab(tab) && tab.sessionId === sessionId) return { tabId: tab.id, leafId: null };
  }
  return null;
}

export function locateSessionAcrossLayouts(
  state: WorkspaceState,
  sessionId: string,
): { worktreePath: string | null; tabId: string; leafId: string | null } | null {
  const inActive = locateSessionLeaf(state.layout, sessionId);
  if (inActive) return { worktreePath: null, ...inActive };
  for (const [path, parked] of Object.entries(state.worktreeLayouts ?? {})) {
    const found = locateSessionLeaf(parked, sessionId);
    if (found) return { worktreePath: path, ...found };
  }
  return null;
}

/**
 * Whether a session can actually be navigated to: it exists in the sessions map AND is
 * referenced by a live layout leaf (active or a parked worktree). A session id that lingers
 * only in the map without a root leaf, or a closed session, is not navigable. This mirrors
 * exactly what the FOCUS_EXISTING_SESSION reducer will accept.
 */
/**
 * Where a pane spawned by agent control lands in this window. A child whose parent pane is in
 * the visible layout becomes a split beside the parent's leaf, adopting the live backend session
 * (nothing is spawned or closed). A parent held elsewhere in this window (a parked worktree)
 * gets the child as a tab in the parent's worktree. A pane this window already shows, a parent
 * this window does not hold, or another project's pane is left alone (`null`).
 */
export type SpawnedAgentAdoption =
  | { kind: "split"; action: Extract<WorkspaceAction, { type: "SPLIT_PANE" }> }
  | { kind: "tab"; worktreePath: string; backend: PreSpawnedBackend };

export function planSpawnedAgentAdoption(
  state: WorkspaceState,
  event: AgentSpawnedEvent,
  identity: { incarnation: string | null; targetEpoch: string | null; frontendSessionId: string; newLeafId: string },
): SpawnedAgentAdoption | null {
  if (!event.parentSessionId && !event.remoteTerminal) return null;
  if (state.workspaceId !== undefined && state.workspaceId !== event.workspaceId) return null;
  const sessions = Object.values(state.sessions);
  if (sessions.some((session) => session.backendSessionId === event.sessionId)) return null;
  if (event.remoteTerminal) {
    // A terminal a remote device opened: a background tab in its worktree. An SSH host names no
    // directory, so it lands in the project's first worktree.
    const worktree = event.cwd
      ? state.worktrees.find((candidate) => canonicalWorktreeKey(candidate.path) === canonicalWorktreeKey(event.cwd!))
      : state.worktrees[0];
    return worktree
      ? {
          kind: "tab",
          worktreePath: worktree.path,
          backend: { sessionId: event.sessionId, daemonEpoch: event.daemonEpoch, incarnation: identity.incarnation },
        }
      : null;
  }
  const parent = sessions.find((session) => session.backendSessionId === event.parentSessionId);
  if (!parent) return null;
  // The event names the serving daemon; a proxy pane is bound to the paired machine's epoch.
  const daemonEpoch = isPairedProxySessionId(event.sessionId) ? identity.targetEpoch : event.daemonEpoch;
  const backend: PreSpawnedBackend = {
    sessionId: event.sessionId,
    ...(event.agent ? { agentType: event.agent } : {}),
    daemonEpoch,
    incarnation: identity.incarnation,
  };
  const placed = locateSessionLeaf(state.layout, parent.id);
  if (!placed) {
    const worktreePath = sessionWorktreePath(parent);
    return worktreePath ? { kind: "tab", worktreePath, backend } : null;
  }
  const session: TerminalSession = {
    id: identity.frontendSessionId,
    cwd: event.cwd ?? parent.cwd,
    worktreePath: sessionWorktreePath(parent),
    workspaceId: parent.workspaceId,
    worktree: parent.worktree,
    backendSessionId: event.sessionId,
    ...(event.agent ? { agentType: event.agent } : {}),
    ...(daemonEpoch !== null ? { daemonEpoch } : {}),
    ...(identity.incarnation !== null ? { incarnation: identity.incarnation } : {}),
    lifecycle: "working",
  };
  return {
    kind: "split",
    action: {
      type: "SPLIT_PANE",
      tabId: placed.tabId,
      ...(placed.leafId ? { targetLeafId: placed.leafId } : {}),
      direction: "horizontal",
      position: "second",
      newLeafId: identity.newLeafId,
      session,
    },
  };
}

export function hasNavigableSession(state: WorkspaceState, sessionId: string): boolean {
  return Boolean(state.sessions[sessionId]) && locateSessionAcrossLayouts(state, sessionId) !== null;
}

// resolvePairedStartup is imported from ../lib/remoteProject

type LogicalSpawnRequest = {
  workspaceId: string;
  worktree: WorktreeIdentity | null;
  cwd?: string | null;
  shell?: string | null;
  inheritFromSessionId?: string | null;
  cols?: number;
  rows?: number;
  startup?: SpawnTerminalRequest["startup"];
};

function logicalStartup(request: LogicalSpawnRequest): SpawnTerminalRequest["startup"] {
  if (request.startup) return request.startup;
  return resolvePairedStartup(request.workspaceId);
}

function replayLogicalSpawn(startup: SpawnTerminalRequest["startup"], error: unknown): boolean {
  if (startup?.kind === "agentContinue") return false;
  return isAmbiguousRendererTransportError(error);
}

/** Geometry measurement must never block a spawn: any failure means "unavailable". */
async function measureFor(services: WorkspaceServices, target: InitialGeometryTarget): Promise<InitialPtyGrid | null> {
  if (!services.measureInitialGeometry) return null;
  try {
    return await services.measureInitialGeometry(target);
  } catch {
    return null;
  }
}

async function spawnTerminalForLogicalAction(
  services: WorkspaceServices,
  request: LogicalSpawnRequest,
): Promise<string> {
  const clientRequestId = createClientRequestId();
  const startup = logicalStartup(request);
  const stableRequest = { ...request, clientRequestId, ...(startup ? { startup } : {}) };
  try {
    return await services.spawnTerminal(stableRequest);
  } catch (error) {
    if (!replayLogicalSpawn(startup, error)) throw error;
    return services.spawnTerminal(stableRequest);
  }
}

async function spawnDetailedForLogicalAction(
  services: WorkspaceServices,
  request: LogicalSpawnRequest,
): Promise<Awaited<ReturnType<NonNullable<WorkspaceServices["spawnTerminalDetailed"]>>>> {
  const clientRequestId = createClientRequestId();
  const startup = logicalStartup(request);
  const stableRequest = { ...request, clientRequestId, ...(startup ? { startup } : {}) };
  const spawnDetailed = services.spawnTerminalDetailed!;
  try {
    return await spawnDetailed(stableRequest);
  } catch (error) {
    if (!replayLogicalSpawn(startup, error)) throw error;
    return spawnDetailed(stableRequest);
  }
}

function isAmbiguousRendererTransportError(error: unknown): boolean {
  if (!error || typeof error !== "object") return true;
  const code = (error as { code?: unknown }).code;
  return code === undefined || code === "UNKNOWN";
}

/**
 * Whether a refused close of `session` must keep its panes. A session with no reachable backend
 * cannot answer, so its panes go at once.
 */
function closeCanBeRefused(session: TerminalSession): boolean {
  if (!session.backendSessionId || localSplitIntent(session)) return false;
  if (session.lifecycle === "exited" || session.lifecycle === "failed" || session.lifecycle === "starting") return false;
  if (session.remoteConnectionState != null && session.remoteConnectionState !== "connected") return false;
  return session.reconnectLifecycle == null || session.reconnectLifecycle === "idle";
}

/**
 * Returns the error of a refused close. A close that has not answered in time counts as accepted
 * for now; a refusal that arrives later goes to `onLateRefusal`.
 */
async function refusedClose(close: Promise<void>, onLateRefusal: (error: unknown) => void): Promise<unknown> {
  let timedOut = false;
  void close.catch((error: unknown) => {
    if (timedOut && toIpcError(error).code !== "SESSION_NOT_FOUND") onLateRefusal(error);
  });
  let timer: ReturnType<typeof setTimeout> | undefined;
  const timeout = new Promise<null>((resolve) => {
    timer = setTimeout(() => {
      timedOut = true;
      resolve(null);
    }, LAST_TAB_EXIT_TIMEOUT_MS);
  });
  try {
    return await Promise.race([close.then(() => null), timeout]);
  } catch (error) {
    return toIpcError(error).code === "SESSION_NOT_FOUND" ? null : error;
  } finally {
    clearTimeout(timer);
  }
}

function showCloseError(error: unknown) {
  toastError(
    error,
    "Couldn't close the session; it may still be running.",
  );
}

async function closeBackendSession(
  session: TerminalSession | undefined,
  services: WorkspaceServices,
  options?: { removePanes?: boolean },
) {
  if (session && localSplitIntent(session)) {
    await cancelLocalSplit(session.id);
    return;
  }
  if (!session?.backendSessionId) return;
  try {
    await (options
      ? services.closeTerminal(session.backendSessionId, options)
      : services.closeTerminal(session.backendSessionId));
  } finally {
    terminalEventBus.clearSession(session.backendSessionId);
  }
}

/** Closes a PTY that never became bound to its pane, clearing its buffered events. */
async function closeOrphanBackend(
  backendSessionId: string,
  services: WorkspaceServices,
  place: SessionPlace,
  getSessions: () => WorkspaceState["sessions"],
  closeUnused: typeof closeUnusedSession = closeUnusedSession,
) {
  await closeUnused(backendSessionId, {
    place,
    getSessions,
    close: async () => {
      try {
        await services.closeTerminal(backendSessionId);
      } catch (error) {
        console.warn("Failed to close unowned terminal session:", backendSessionId, error);
      } finally {
        terminalEventBus.clearSession(backendSessionId);
      }
    },
  });
}

function isHealthyLocalPty(session: TerminalSession): boolean {
  if (!session.backendSessionId) return false;
  if (isRemoteWorkspaceId(session.workspaceId) || isPairedWorkspaceId(session.workspaceId)) return false;
  if (session.lifecycle !== "working" && session.lifecycle !== "waiting" && session.lifecycle !== "running") return false;
  if (session.remoteConnectionState != null && session.remoteConnectionState !== "connected") return false;
  return session.reconnectLifecycle == null || session.reconnectLifecycle === "idle";
}

function warnRejectedCloses(results: PromiseSettledResult<unknown>[], sessions: TerminalSession[]) {
  results.forEach((result, index) => {
    if (result.status === "rejected") {
      console.warn("Failed to close terminal session:", sessions[index]?.backendSessionId ?? sessions[index]?.id, result.reason);
    }
  });
}

async function closeBackendSessionAndWait(session: TerminalSession | undefined, services: WorkspaceServices) {
  if (session && localSplitIntent(session)) {
    await cancelLocalSplit(session.id);
    return;
  }
  if (!session?.backendSessionId) return;
  const backendSessionId = session.backendSessionId;
  // An exit that is not seen in time does not make an accepted close a refused one.
  const exitPromise = services.waitForTerminalExit(backendSessionId, LAST_TAB_EXIT_TIMEOUT_MS).catch(() => undefined);
  try {
    await services.closeTerminal(backendSessionId, { removePanes: true });
    await exitPromise;
  } finally {
    terminalEventBus.clearSession(backendSessionId);
  }
}

function getActiveWorktree(state: WorkspaceState) {
  return state.worktrees.find((worktree) => worktree.path === state.activeWorktreePath) ?? state.worktrees[0] ?? null;
}

/**
 * Automatic fallback label for a new terminal tab: the worktree's branch. The visible text is
 * resolved live from the terminal title (see state/tabDisplay.ts), which also disambiguates
 * identical names, so no ordinal is baked into the stored label.
 */
function nextTabLabel(worktree: Worktree) {
  const branch = worktree.branch?.replace(/^refs\/heads\//, "") ?? "";
  const parts = branch.split("/");
  return isManagedBranchPrefix(parts[0]) && parts.length > 2
    ? parts.slice(2).join("/")
    : branch && branch !== "orca-lite"
      ? branch
      : "main";
}

function mapBackendLifecycle(payload: TerminalLifecyclePayload): TerminalLifecycle {
  if (payload.state === "started") return "working";
  if (payload.state === "failed") return "failed";
  return "exited";
}

function createClientRequestId() {
  return globalThis.crypto?.randomUUID?.() ?? `${Date.now()}-${Math.random().toString(36).slice(2)}`;
}

function collectPreviewIds(state: { layout: LayoutState; worktreeLayouts?: Record<string, LayoutState> }): Set<string> {
  const ids = new Set<string>();
  const layouts = [state.layout, ...Object.values(state.worktreeLayouts ?? {})];
  for (const layout of layouts) {
    for (const tab of layout.tabs) {
      if (tab.kind === "file") ids.add(tab.previewId);
    }
    for (const pane of Object.values(layout.layoutsByTabId ?? {})) {
      for (const content of Object.values(pane.contentsByLeafId ?? {})) {
        if (content.kind === "file") ids.add(content.previewId);
      }
    }
  }
  return ids;
}

/** Releases controllers no layout references. The registry is process-wide while only one
 * workspace is mounted, so previews parked in other workspaces' snapshots stay live. */
function releaseOrphanPreviews(state: WorkspaceState) {
  const live = collectPreviewIds(state);
  for (const [snapshotWorkspaceId, snapshot] of listWorkspaceSnapshots()) {
    if (snapshotWorkspaceId === state.workspaceId) continue;
    for (const id of collectPreviewIds(snapshot)) live.add(id);
  }
  for (const id of listFilePreviewIds()) {
    if (!live.has(id)) void releaseFilePreview(id);
  }
}

function createId(prefix: string) {
  const randomPart = globalThis.crypto?.randomUUID?.() ?? `${Date.now()}-${Math.random().toString(36).slice(2)}`;
  return `${prefix}:${randomPart}`;
}

/**
 * Stamps the ids a reducer would otherwise mint on the action itself.
 *
 * `dispatch` reduces every action once and publishes that tree to `stateRef`, the store, the
 * workspace snapshot and the HMR stash. Stamping the ids on the action keeps that reduction a pure
 * function of (state, action): reducing the same stamped action again -- a test, a replay -- yields
 * the same leaf/group ids instead of minting new ones.
 *
 * Direct `workspaceReducer` / `layoutReducer` calls (unit tests, parked-snapshot writes) get an
 * action without these fields and keep minting their own ids.
 */
export function withPreMintedActionIds(action: WorkspaceAction): WorkspaceAction {
  switch (action.type) {
    case "ADD_TAB_WITH_SESSION":
      return action.leafId ? action : { ...action, leafId: createId("leaf") };
    case "MOVE_TAB_TO_SPLIT":
      return action.newGroupId ? action : { ...action, newGroupId: createId("group") };
    case "MOVE_TAB_TO_PANE_SPLIT":
      return action.movedLeafId ? action : { ...action, movedLeafId: createId("leaf:moved") };
    default:
      return action;
  }
}
