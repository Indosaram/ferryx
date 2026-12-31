import { Loader2, RefreshCw, Settings2, TerminalSquare } from "lucide-react";
import { useEffect, useId, useLayoutEffect, useRef, useState, useSyncExternalStore } from "react";
import type { TerminalActivity } from "../lib/activity";
import { isMonochromeAgentLogo, resolveAgentLogo } from "../lib/agentIcon";
import { getAgentReconnectAffordance } from "../lib/agentResumeAffordance";
import { hubOnlyResumeText } from "../lib/rolePanes";
import { agentDisplayNameForType } from "../lib/agentTitle";
import { Button } from "./ui/button";
import { cn } from "../lib/cn";
import { localSplitIntent, retryLocalSplit, cancelLocalSplit } from "../lib/localSplitLifecycle";
import { isPairedProxySessionId, isPairedWorkspaceId, isPendingSshSessionId, isRemoteWorkspaceId, resolvePairedStartup } from "../lib/remoteProject";
import { canReplaceShellSession } from "../lib/shellReplacement";
import { TERMINAL_HELD } from "../lib/unusedSession";
import { sshInstallTitle, useSshInstallPhase } from "../lib/sshInstallProgress";
import { openMachineSettings } from "../lib/browserExtensions";
import { formatOutageDuration, isAccessRefusal, isOpenElsewhere, paneHolder, recoveryReasonCode, recoveryReasonCopy, spawnFailureReason, sshAccessRefusedCopy, TERMINAL_UNCONFIRMED } from "../lib/recoveryReasonCopy";
import { errorDetail, plainError, userFacingError, type PlainError } from "../lib/userFacingError";
import { ErrorNote } from "./ui/ErrorNote";
import { isMachineAwaited, subscribeMachineContact } from "../lib/machineContact";
import { pairedHostInventory } from "../lib/pairedHostInventory";
import { canRetryPane, isOwnerManagedPane, isPaneEnded, isPaneEndedByOwner, isPaneRestoring, isPaneUnsaved, paneContinuityNotice, paneRetryRefusal } from "../lib/paneContinuity";
import {
  getPairedHostReachability,
  subscribePairedHostReachability,
  type ReachabilityState,
} from "../lib/pairedHostReachability";
import { isTransientRemoteReconnectError } from "../lib/pairedRemoteWatcher";
import { TRANSIENT_AUTO_RESUME_RETRY_DELAYS_MS } from "../lib/agentAutoResume";
import { usePageHidden } from "../lib/pageVisibility";
import { openSettingsSection } from "../lib/browserExtensions";
import {
  isSessionAutoResumeHeld,
  isSessionSleeping,
  isStandbyBackendSessionId,
  REMOTE_SESSION_GONE_REASON,
  registerSessionSnapshot,
  resumeRegisteredSession,
  setSessionActive,
  setSessionSleeping,
  useSleepingSessionIds,
  getDaemonSuspension,
} from "../lib/sessionLifecycle";
import { toIpcError, type AgentContinueMode } from "../lib/tauri";
import { isMacShortcutPlatform } from "../lib/shortcuts";
import { TERMINAL_SEARCH_DOCK_HEIGHT } from "../lib/terminalSearchLayout";
import type { TerminalSession } from "../lib/types";
import { exitReasonCopy } from "../lib/exitReasonCopy";
import { retryLocalPaneRestore, type LocalRecoveryAdmissionResult } from "../state/workspaceStore";
import { localPaneSessionId } from "../lib/localPaneRebind";
import { isUnadoptedPane, pairedPaneRetry } from "../lib/pairedPaneRebind";
import { NativeTerminalPane, type TerminalPaneContextActions } from "./NativeTerminalPane";
import { ContinueInNewPaneButtons } from "./ContinueInNewPaneButtons";
import { CompatibilityTerminal } from "./CompatibilityTerminal";
import { isNativeRendererUnavailable, subscribeNativeRendererAvailability } from "../lib/nativeTerminalLifecycle";
import { TerminalSearchOverlay } from "./TerminalSearchOverlay";
import { DagPaneBadge } from "./dag/DagPaneBadge";
import { USAGE_LIMIT_PILL_HEIGHT, UsageLimitPausePill } from "./UsageLimitPausePill";
import {
  isActiveUsageLimitPause,
  usageLimitPauseStore,
  useAutoResumeOnLimitReset,
  useUsageLimitPause,
} from "../lib/usageLimitAutoResume";
import { useAdvancedFeatures } from "../lib/advancedFeatures";
import { remoteHostStore } from "../state/remoteHostStore";

/** The native terminal draws above the page, so a notice beside a running one takes its own rows. */
const UNSAVED_NOTICE_HEIGHT = 28;

type TerminalPaneProps = {
  hostId?: string;
  session: TerminalSession;
  sessions?: Readonly<Record<string, TerminalSession>> | readonly TerminalSession[];
  active: boolean;
  inputActive?: boolean;
  activity?: TerminalActivity;
  needsAttention?: boolean;
  searchOpen?: boolean;
  onCloseSearch?: () => void;
  onReconnect?: (sessionId: string) => Promise<void> | void;
  /** Finds this pane's own session again and never starts another one, so it may run unasked. */
  onAutoReconnect?: (sessionId: string) => Promise<void> | void;
  onRefreshSessionIdentity?: (sessionId: string, onResult: (result: LocalRecoveryAdmissionResult) => void, targetWorkspaceId?: string, takeover?: boolean) => () => void;
  /** `startNew` starts a shell without looking for the terminal the pane had. */
  onOpenNewShell?: (sessionId: string, options?: { startNew?: boolean }) => Promise<void> | void;
  onBackendSessionUnavailable?: (
    sessionId: string,
    backendSessionId: string,
    reason: string,
    bindingKey?: string | null,
  ) => void;
  continuationModes?: readonly AgentContinueMode[];
  onContinueInNewPane?: (mode: AgentContinueMode) => void;
  continuationHeld?: boolean;
  paneContextActions?: TerminalPaneContextActions;
};

/** How long a reconnect may run before its notice takes pane space. */
export const OUTAGE_NOTICE_GRACE_MS = 1500;

/** How long a pane may wait for its machine before the notice says that it isn't answering. */
export const MACHINE_SILENT_NOTICE_MS = 10_000;

/** Capped backoff delays (ms) for automatic pane reconnection attempts. */
export const PANE_RECONNECT_RETRY_DELAYS_MS = [2_000, 5_000, 10_000, 20_000, 30_000] as const;

function friendlyAgentName(agentType: string | null | undefined): string {
  if (!agentType) return "Agent";
  const clean = agentType.trim().toLowerCase();
  const matched = agentDisplayNameForType(clean);
  if (matched) return matched;
  return `${clean.charAt(0).toUpperCase()}${clean.slice(1)}`;
}

function resolveAffordanceErrorDescription(affordance: ReturnType<typeof getAgentReconnectAffordance>): string | null {
  switch (affordance.status) {
    case "conflict":
      if (affordance.conflictingSessionId) {
        return `This session is already active in another pane (${affordance.conflictingSessionId}).`;
      }
      return "This session is already active in another pane.";
    case "missing_reference":
      return "Session reference unavailable.";
    case "hub_only":
      return hubOnlyResumeText();
    case "unsupported": {
      const name = friendlyAgentName(affordance.agentType);
      return `${name} sessions cannot be reconnected.`;
    }
    case "failed": {
      const code = affordance.error?.code;
      if (code === "AGENT_RESUME_INVALID") {
        return "This session has an invalid reconnect reference.";
      }
      if (code === "AGENT_SESSION_CONFLICT") {
        return "This session is already active in another pane.";
      }
      if (code === "AGENT_RESUME_UNSUPPORTED") {
        const name = friendlyAgentName(affordance.agentType);
        return `${name} sessions cannot be reconnected.`;
      }
      if (code === "DAEMON_PROTOCOL_MISMATCH") {
        return "Ferryx versions don't match while reconnecting. Update Ferryx on both sides.";
      }
      if (code === "DAEMON_UPDATE_PENDING") {
        return "Update installed; this terminal reconnects after the previous version's terminals close.";
      }
      return "Reconnect failed.";
    }
    default:
      return null;
  }
}

/** One request per press; the button stays disabled until the owner answers, and a refusal is shown. */
function PaneRetryButton({ retry }: { retry: () => Promise<void> }) {
  const [pending, setPending] = useState(false);
  const [error, setError] = useState<PlainError | null>(null);
  return (
    <>
      {error ? <ErrorNote error={error} /> : null}
      <Button
        type="button"
        size="sm"
        variant="secondary"
        className="h-7 text-[11px]"
        disabled={pending}
        onClick={() => {
          setPending(true);
          setError(null);
          retry()
            .catch((failure: unknown) => {
              const { code, details } = toIpcError(failure);
              const fallback = userFacingError(failure, {
                lead: "Couldn't restore this terminal.",
              });
              setError({ text: paneRetryRefusal(code, details, fallback), detail: errorDetail(failure) });
            })
            .finally(() => setPending(false));
        }}
      >
        Retry
      </Button>
    </>
  );
}

export function TerminalPane({
  hostId,
  session,
  sessions,
  active,
  inputActive = active,
  activity,
  needsAttention,
  searchOpen,
  onCloseSearch,
  onReconnect,
  onAutoReconnect,
  onRefreshSessionIdentity,
  onOpenNewShell,
  onBackendSessionUnavailable,
  continuationModes,
  onContinueInNewPane,
  continuationHeld = false,
  paneContextActions,
}: TerminalPaneProps) {
  const [pendingLocal, setPendingLocal] = useState(false);
  // Linux/Windows native children stack above the webview. Keep search in a
  // separate strip rather than hiding/detaching the terminal it needs to query.
  const dockSearch = Boolean(searchOpen && !isMacShortcutPlatform());
  const advancedFeatures = useAdvancedFeatures();
  const [replacementError, setReplacementError] = useState<PlainError | null>(null);
  const [heldError, setHeldError] = useState<string | null>(null);
  const showReplacementFailure = (failure: unknown) => {
    const error = toIpcError(failure);
    const reason = spawnFailureReason(error);
    setReplacementError({ text: reason, detail: errorDetail(failure) });
    setHeldError(error.code === TERMINAL_HELD ? reason : null);
  };
  const [retryState, setRetryState] = useState<"idle" | "checking" | "failed">("idle");
  const [confirmReplace, setConfirmReplace] = useState(false);
  const [now, setNow] = useState(() => Date.now());
  const titleId = useId();
  const descId = useId();
  const autoResumeKeyRef = useRef<string | null>(null);
  const autoResumeRetryCountRef = useRef(0);
  const autoResumeRetryTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const [autoResumeRetryTick, setAutoResumeRetryTick] = useState(0);
  const admissionDisposeRef = useRef<(() => void) | null>(null);
  // Connection and exit states dock to the pane's bottom edge instead of covering it. The bar's
  // measured height is taken out of the native viewport, so a native child surface (which stacks
  // above the webview on Windows/Linux) never hides it and the last frame stays readable.
  const statusBarRef = useRef<HTMLDivElement | null>(null);
  const enterHintRef = useRef<HTMLElement | null>(null);
  const [statusBarHeight, setStatusBarHeight] = useState(0);
  const [statusBarHasAction, setStatusBarHasAction] = useState(false);
  const nativeRendererUnavailable = useSyncExternalStore(
    subscribeNativeRendererAvailability,
    isNativeRendererUnavailable,
  );
  const usageLimitPause = useUsageLimitPause(session.id);
  const globalAutoResumeOnLimitReset = useAutoResumeOnLimitReset();
  const activeUsageLimitPause = isActiveUsageLimitPause(usageLimitPause) ? usageLimitPause : null;

  const mountedRef = useRef(true);
  const currentAutoResumeKey = `${session.id}:${session.backendSessionId ?? "none"}`;
  const activeAutoResumeKeyRef = useRef(currentAutoResumeKey);
  activeAutoResumeKeyRef.current = currentAutoResumeKey;

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  useEffect(() => {
    return () => {
      admissionDisposeRef.current?.();
      admissionDisposeRef.current = null;
      if (autoResumeRetryTimerRef.current !== null) {
        clearTimeout(autoResumeRetryTimerRef.current);
        autoResumeRetryTimerRef.current = null;
      }
    };
  }, [session.id, session.backendSessionId]);
  const sleepingSessionIds = useSleepingSessionIds();
  // The store is the source of truth for native paired-terminal support, and it flips while the
  // app runs (an upgrade installs the proxy, a setting is toggled). Reading it through the store's
  // subscription keeps the pane in step; a one-shot getState() would freeze the first answer.
  const pairedMachineFeaturesEnabled = useSyncExternalStore(
    remoteHostStore.subscribe,
    () => remoteHostStore.getState().machineFeaturesEnabled,
  );

  const splitIntent = localSplitIntent(session);
  const splitPending = Boolean(splitIntent && session.reconnectLifecycle !== "idle" && session.reconnectLifecycle !== "failed");

  // An SSH pane whose backend is confirmed gone sits on a standby backend like a lazily restored
  // local pane: it takes the local presentation and is resumed (agent) or reopened (shell) on the
  // same remote host. Only a pane that still owns a remote target uses the SSH reattach overlay.
  const isSshSession = isRemoteWorkspaceId(session.workspaceId) && !isStandbyBackendSessionId(session.backendSessionId);
  // A paired pane talks to its own machine's daemon, not to an SSH helper. It takes the local
  // presentation (a paired backend is replaced through the daemon, never reattached by an SSH
  // helper), but its copy must name the paired machine instead of a local shell.
  const isPairedSession = isPairedWorkspaceId(session.workspaceId) && !isStandbyBackendSessionId(session.backendSessionId);
  const isPairedEnded = isPairedSession && isPaneEndedByOwner(session);
  const isRemoteGone = session.backendUnavailableReason === REMOTE_SESSION_GONE_REASON &&
    isStandbyBackendSessionId(session.backendSessionId);
  const isSpawning = session.reconnectLifecycle === "spawning" || session.reconnectLifecycle === "validating";
  const sshInstallPhase = useSshInstallPhase(
    session.workspaceId,
    isSshSession && (isSpawning || (pendingLocal && session.recoveryState?.phase === "startFailed")),
  );
  // The local daemon answers "connected" for a restored pane until it notices that the link is gone,
  // so until the machine itself has answered, that is not yet a live pane.
  const isMachineAwaitedForPane = useSyncExternalStore(subscribeMachineContact, () => isMachineAwaited(session.workspaceId));
  const reportedState = isSshSession && isPaneEndedByOwner(session) ? "expired" : session.remoteConnectionState;
  const remoteState = isMachineAwaitedForPane && isPairedSession && !isPairedEnded && session.backendSessionId !== null &&
    (reportedState === "connected" || reportedState === undefined) ? "reconnecting" : reportedState;
  const openElsewhere = isSshSession && isOpenElsewhere(session);
  const recoveryState = openElsewhere ? { phase: "blocked" as const, reason: "CONTROL_CONFLICT" } : session.recoveryState;
  const isStartFailed = recoveryState?.phase === "startFailed" && !isSpawning;
  // Automatic SSH recovery slows down after its attempt limit, but the pane keeps reconnecting.
  const isSshAutoRetryPaused = isSshSession && !isStartFailed && session.remoteAutoRetryPaused === true &&
    recoveryState?.phase !== "recovering" && recoveryState?.phase !== "blocked" && recoveryState?.phase !== "exited" &&
    !isSpawning && remoteState !== "connected" && remoteState !== "expired" && remoteState !== "legacyLost";
  const isSshReconnecting = isSshSession && !isSshAutoRetryPaused && recoveryState?.phase !== "blocked" && recoveryState?.phase !== "exited" &&
    (recoveryState?.phase === "recovering" || remoteState === "reconnecting" || isSpawning);
  // `missing` means the background service we queried does not know this session (a draining predecessor may
  // still own it, or restore has not completed). That is a recoverable transport-level outage, so
  // it takes the same recoverable branch as `disconnected` and never the terminal expired branch.
  const isSshDisconnected = isSshAutoRetryPaused ||
    (isSshSession && !isStartFailed && recoveryState?.phase !== "recovering" && recoveryState?.phase !== "blocked" && recoveryState?.phase !== "exited" && !isSpawning && (remoteState === "disconnected" || remoteState === "missing" || (!remoteState && (session.backendSessionId === null || session.lifecycle === "exited"))));
  const isSshExpired = isSshSession && recoveryState?.phase !== "recovering" && recoveryState?.phase !== "blocked" && !isSpawning && remoteState === "expired";
  // The notice at the top of the pane says why.
  const isSshRestoreFailed = isSshExpired && session.lifecycle === "exited" && isPaneEnded(session.continuity) &&
    !isPaneEndedByOwner(session);
  const isSshLegacyLost = isSshSession && recoveryState?.phase !== "recovering" && recoveryState?.phase !== "blocked" && recoveryState?.phase !== "exited" && !isSpawning && remoteState === "legacyLost";
  const isRecoveryRecovering = recoveryState?.phase === "recovering";
  const isRecoveryBlocked = recoveryState?.phase === "blocked";
  const isRecoveryExited = recoveryState?.phase === "exited";
  const holder = paneHolder(session);
  const showSshOverlay = isSshSession && (isStartFailed || isRecoveryRecovering || isRecoveryBlocked || isRecoveryExited || isSshReconnecting || isSshDisconnected || isSshExpired || isSshLegacyLost);

  const affordance = getAgentReconnectAffordance(session, sessions);
  // A background service that has not answered yet is a transport-level outage, not a dead shell.
  // Treat it as reconnecting so the pane never claims an exit for a session that is still
  // alive. An in-flight reconnect transaction (`affordance.isReconnecting`) already owns its own
  // progress affordance, so it is excluded here and keeps rendering the disabled retry button.
  const isLocalReconnecting =
    !isSshSession && !affordance.isReconnecting && !isRecoveryBlocked && !isRecoveryExited && (remoteState === "reconnecting" || isSpawning || isRecoveryRecovering);
  // No proxy, so no terminal: only this notice says what the pane is waiting for.
  const isAwaitingProxy = isLocalReconnecting && isUnadoptedPane(session);
  const isLocalDisconnected = !isSshSession && !isPairedEnded && !isStartFailed && !isRecoveryRecovering && !isRecoveryBlocked && !isSpawning && (remoteState === "disconnected" || remoteState === "missing");
  const isLocalExited = !isSshSession && (isRecoveryExited || (!isRecoveryBlocked && !isRecoveryRecovering && (splitIntent ? session.lifecycle === "exited" : (
    isLocalReconnecting ||
    isLocalDisconnected ||
    session.backendSessionId === null ||
    isStandbyBackendSessionId(session.backendSessionId) ||
    session.lifecycle === "exited"
  ))));
  const isExited = isSshSession ? showSshOverlay : isRecoveryBlocked || isRecoveryRecovering || isLocalExited;
  const isSshLost = isSshSession && !isStartFailed && !isRecoveryBlocked && !isRecoveryExited && !isSshExpired && !isSshLegacyLost &&
    (isSshReconnecting || isSshDisconnected);
  const isLocalLost = !isSshSession && !isPairedEnded && !isStartFailed && !isRecoveryBlocked && !isRecoveryExited &&
    (isLocalReconnecting || isLocalDisconnected || (isPairedSession && session.backendSessionId !== null && session.lifecycle === "exited"));
  // The owner is starting this pane's process again: nothing has ended, whatever else the pane says.
  const isRestoring = isPaneRestoring(session) && !isStartFailed && !isRecoveryBlocked && !isRecoveryExited;
  const isConnectionLost = isSshLost || isLocalLost || (isExited && isRestoring);
  const isPairedUnavailableView =
    isPairedWorkspaceId(session.workspaceId) &&
    (!session.backendSessionId || session.remoteConnectionState === "expired") &&
    !(session.reconnectLifecycle === "spawning" || session.lifecycle === "working") &&
    (!pairedMachineFeaturesEnabled || !onOpenNewShell);
  const isPairedMachineUnreachable = isPairedUnavailableView && session.remoteConnectionState !== "expired";
  /* The overlay's machine-readable phase, so tests and styling read a token instead of the copy. */
  const paneState = isConnectionLost ? "reconnecting" : isExited ? "disconnected" : "live";
  const isSuspended =
    !isExited && (sleepingSessionIds.has(session.id) || session.processState === "suspended");
  const isAgentSession = Boolean(
    (session.agentType && session.agentType.trim().length > 0) ||
      affordance.agentType ||
      session.providerSession ||
      (activity?.isAgent && activity?.agentType),
  );
  const effectiveAgentType =
    affordance.agentType ??
    (session.agentType && session.agentType.trim().length > 0 ? session.agentType.trim() : null) ??
    (activity?.isAgent && activity?.agentType ? activity.agentType : null);
  const agentName = friendlyAgentName(effectiveAgentType);
  const logo = resolveAgentLogo(effectiveAgentType);
  const isMonochrome = isMonochromeAgentLogo(effectiveAgentType);

  const isPending = pendingLocal || isSpawning || (isSshSession ? isSshReconnecting : affordance.isReconnecting || isLocalReconnecting);
  // A lazily restored shell carries a frontend-only standby id: no process runs and a new one
  // starts on demand. Nothing crashed, so an exit notice told users the wrong story. Name the
  // real state instead: starting, waiting for focus, not running, or failed to start.
  const isStandby =
    !isSshSession &&
    isStandbyBackendSessionId(session.backendSessionId) &&
    !isLocalReconnecting &&
    !isLocalDisconnected;
  const isStandbyShell = isStandby && !isAgentSession;
  // A local agent pane keeps its own reconnect actions; any other pane that never started offers one
  // action, starting it again.
  const offersStartRetry = isStartFailed && (isSshSession || !isAgentSession);
  const canReattach = Boolean(
    !isPairedEnded &&
    session.backendSessionId &&
    !isStandbyBackendSessionId(session.backendSessionId) &&
    onReconnect
  );
  const [exitedAt, setExitedAt] = useState<number | null>(null);
  const canRetryRecovery =
    recoveryState?.phase === "blocked" &&
    Boolean(onRefreshSessionIdentity) &&
    Boolean(session.backendSessionId);
  const affordanceDescription = resolveAffordanceErrorDescription(affordance);
  // The blocked branch prints its own reason line, and lost connections show only the spinner,
  // so the description only carries what no other line on the bar shows.
  const rawDescription =
    replacementError || isConnectionLost
      ? null
      : isSshSession
        ? isRecoveryBlocked || isSshReconnecting || isSshRestoreFailed ? null : recoveryState?.reason ?? session.remoteFailure?.message ?? null
        : isRecoveryBlocked || isLocalReconnecting
          ? null
          : isAgentSession
            ? affordanceDescription ? null : session.backendUnavailableReason ?? null
            : session.backendUnavailableReason ?? null;
  const plainDescription =
    replacementError || isConnectionLost
      ? null
      : !isSshSession && !isRecoveryBlocked && !isLocalReconnecting
        ? isAgentSession
          ? affordanceDescription ?? recoveryReasonCopy(rawDescription)
          : recoveryReasonCopy(rawDescription) ?? affordanceDescription
        : recoveryReasonCopy(rawDescription);
  const hasErrorDescription = Boolean((replacementError && !isConnectionLost) || plainDescription);
  const errorDescriptionCode = replacementError || isConnectionLost ? null : recoveryReasonCode(rawDescription);
  const blockedReasonFallback = "Recovery is blocked.";
  const blockedReason = (isSshSession && !isPairedProxySessionId(session.backendSessionId) && recoveryState?.reason === "auth_revoked"
    ? sshAccessRefusedCopy()
    : recoveryReasonCopy(recoveryState?.reason)) ?? blockedReasonFallback;
  const blockedReasonText = retryState === "failed"
    ? "Retry didn't reconnect. " + blockedReason
    : blockedReason;

  // Asking again cannot restore access the other computer refused; its settings can.
  const machineSettingsButton = isRecoveryBlocked && isAccessRefusal(recoveryState?.reason) ? (
    <Button type="button" size="sm" variant="ghost" onClick={openMachineSettings} className="h-7 shrink-0 text-[11px]">
      <span>Open machine settings</span>
    </Button>
  ) : null;

  const blockedReasonCode = recoveryReasonCode(recoveryState?.reason);

  const liveOutageKey = `${session.id}:${session.backendSessionId ?? ""}`;
  const isLiveSession = !isExited && !isSuspended;
  const [seenLiveKey, setSeenLiveKey] = useState<string | null>(() => (isLiveSession ? liveOutageKey : null));
  const isPairedDisconnected =
    (isPairedSession && isLocalDisconnected) ||
    (isPairedProxySessionId(session.backendSessionId) && isSshDisconnected && !isSshAutoRetryPaused);
  const isTransientPairedDisconnect =
    isPairedDisconnected &&
    session.lifecycle !== "exited" &&
    seenLiveKey === liveOutageKey;

  // A reconnect that settles within the grace window changes nothing on screen: the docked bar
  // would otherwise resize the PTY (SIGWINCH) twice for a blip. Past the window the notice docks.
  const isReconnectingOutage =
    !isRecoveryBlocked &&
    !isRecoveryExited &&
    isConnectionLost;
  // A pane without a proxy has no terminal to spare from a resize.
  const isTransientOutage =
    (!isRecoveryBlocked && !isRecoveryExited && (isSshSession ? isSshReconnecting : isLocalReconnecting) && !isAwaitingProxy) ||
    (!isRecoveryBlocked && !isRecoveryExited && isTransientPairedDisconnect);
  const isRecoverableOutage = !isRecoveryBlocked && !isRecoveryExited && isConnectionLost;

  const needsAutoReconnect =
    isConnectionLost &&
    !isSpawning &&
    session.reconnectLifecycle !== "spawning" &&
    session.reconnectLifecycle !== "validating" &&
    session.reconnectLifecycle !== "binding" &&
    Boolean(onAutoReconnect) &&
    Boolean(session.backendSessionId) &&
    !isStandbyBackendSessionId(session.backendSessionId) &&
    (isSshDisconnected || isLocalDisconnected || isAwaitingProxy || (isPairedSession && !isPairedEnded && session.lifecycle === "exited"));

  const onAutoReconnectRef = useRef(onAutoReconnect);
  onAutoReconnectRef.current = onAutoReconnect;

  useEffect(() => {
    if (!needsAutoReconnect) return;
    let cancelled = false;
    let attempt = 0;
    let inFlight = false;
    let timer: ReturnType<typeof setTimeout> | null = null;
    const schedule = (delayMs: number) => {
      if (cancelled) return;
      if (timer !== null) clearTimeout(timer);
      timer = setTimeout(() => {
        timer = null;
        void runAttempt();
      }, delayMs);
    };
    const runAttempt = async () => {
      if (cancelled || inFlight) return;
      const reconnect = onAutoReconnectRef.current;
      if (!reconnect) return;
      inFlight = true;
      try {
        await Promise.resolve(reconnect(session.id));
      } catch {
        // Keep retrying silently while the connection is lost.
      } finally {
        inFlight = false;
        if (!cancelled) {
          attempt += 1;
          const nextDelay = PANE_RECONNECT_RETRY_DELAYS_MS[
            Math.min(attempt, PANE_RECONNECT_RETRY_DELAYS_MS.length - 1)
          ];
          schedule(nextDelay);
        }
      }
    };
    schedule(PANE_RECONNECT_RETRY_DELAYS_MS[0]);
    const onOnline = () => {
      if (cancelled || inFlight) return;
      attempt = 0;
      schedule(0);
    };
    const eventTarget = typeof window === "undefined" ? null : window;
    eventTarget?.addEventListener("online", onOnline);
    return () => {
      cancelled = true;
      if (timer !== null) clearTimeout(timer);
      eventTarget?.removeEventListener("online", onOnline);
    };
  }, [needsAutoReconnect, session.id, session.backendSessionId]);

  useEffect(() => {
    if (!isPairedMachineUnreachable) return;
    let cancelled = false;
    let attempt = 0;
    let inFlight = false;
    let timer: ReturnType<typeof setTimeout> | null = null;
    const schedule = (delayMs: number) => {
      if (cancelled) return;
      if (timer !== null) clearTimeout(timer);
      timer = setTimeout(() => {
        timer = null;
        void runRefresh();
      }, delayMs);
    };
    const runRefresh = async () => {
      if (cancelled || inFlight) return;
      inFlight = true;
      try {
        await pairedHostInventory.refresh();
      } catch {
        // Keep retrying silently while that computer is unreachable.
      } finally {
        inFlight = false;
        if (!cancelled) {
          attempt += 1;
          const nextDelay = PANE_RECONNECT_RETRY_DELAYS_MS[
            Math.min(attempt, PANE_RECONNECT_RETRY_DELAYS_MS.length - 1)
          ];
          schedule(nextDelay);
        }
      }
    };
    schedule(PANE_RECONNECT_RETRY_DELAYS_MS[0]);
    const onOnline = () => {
      if (cancelled || inFlight) return;
      attempt = 0;
      schedule(0);
    };
    const eventTarget = typeof window === "undefined" ? null : window;
    eventTarget?.addEventListener("online", onOnline);
    return () => {
      cancelled = true;
      if (timer !== null) clearTimeout(timer);
      eventTarget?.removeEventListener("online", onOnline);
    };
  }, [isPairedMachineUnreachable]);

  useEffect(() => {
    if (!isRecoverableOutage) setConfirmReplace(false);
  }, [isRecoverableOutage]);
  useEffect(() => {
    if (!isRecoveryBlocked && !isRecoveryRecovering) setRetryState("idle");
  }, [isRecoveryBlocked, isRecoveryRecovering]);

  const refreshIdentity = (refresh: NonNullable<TerminalPaneProps["onRefreshSessionIdentity"]>, takeover: boolean) => {
    if (retryState === "checking") return;
    admissionDisposeRef.current?.();
    setRetryState("checking");
    const onResult = (result: LocalRecoveryAdmissionResult) => {
      if (result.kind === "pending") return;
      setRetryState(result.kind === "blocked" ? "failed" : "idle");
    };
    const dispose = takeover ? refresh(session.id, onResult, undefined, true) : refresh(session.id, onResult);
    admissionDisposeRef.current = typeof dispose === "function" ? dispose : null;
  };

  const handleReconnect = async () => {
    if (isPending && !canRetryRecovery) return;
    if (canRetryRecovery) {
      if (onRefreshSessionIdentity) {
        refreshIdentity(onRefreshSessionIdentity, false);
        return;
      }
      if (!onReconnect) return;
      setPendingLocal(true);
      setReplacementError(null);
      try {
        await onReconnect(session.id);
      } catch (error) {
        setReplacementError(plainError(error, "Couldn't reconnect this session."));
      } finally {
        setPendingLocal(false);
      }
      return;
    }
    if (isSshSession) {
      if (!onReconnect) return;
      setPendingLocal(true);
      setReplacementError(null);
      try {
        await onReconnect(session.id);
      } catch (error) {
        setReplacementError(plainError(error, "Couldn't reconnect this session."));
      } finally {
        setPendingLocal(false);
      }
      return;
    }
    if ((!affordance.canReconnect && !canReattach) || !onReconnect) return;
    setPendingLocal(true);
    setReplacementError(null);
    try {
      await onReconnect(session.id);
    } catch (error) {
      setReplacementError(plainError(error, "Couldn't reconnect this session."));
    } finally {
      setPendingLocal(false);
    }
  };

  const openShell = async (startNew: boolean) => {
    // A local reconnecting overlay is itself "pending", but the user must always be able to escape a
    // session that may never come back (e.g. every PTY died with an OS reboot). A remote overlay is
    // pending for the same reason: its own reconnect may never settle. Only a replacement already
    // in flight (`pendingLocal`) blocks that escape.
    if ((isPending && !isConnectionLost && !isSshSession) || pendingLocal || !onOpenNewShell) return;
    // While the outage is recoverable the old session may still be running; replacing it detaches
    // that work from this pane, so the first press only asks for confirmation.
    if (!startNew && isRecoverableOutage && !confirmReplace) {
      setConfirmReplace(true);
      return;
    }
    setConfirmReplace(false);
    setPendingLocal(true);
    setReplacementError(null);
    try {
      await (startNew ? onOpenNewShell(session.id, { startNew }) : onOpenNewShell(session.id));
    } catch (error) {
      showReplacementFailure(error);
    } finally {
      setPendingLocal(false);
    }
  };
  const handleOpenNewShell = () => openShell(false);

  const handleResume = () => {
    void resumeRegisteredSession(session.id).catch((error) => {
      console.warn("Failed to resume suspended session:", error);
    });
  };

  useEffect(() => {
    if (active && splitIntent && !splitIntent.ready && session.backendSessionId &&
        session.reconnectLifecycle === "idle" && !splitIntent.cancelRequested) {
      void retryLocalSplit(session.id).catch((error) =>
        setReplacementError(plainError(error, "Couldn't start this shell.")),
      );
    }
  }, [active, session.id, session.backendSessionId, session.reconnectLifecycle, splitIntent]);

  useEffect(() => {
    registerSessionSnapshot(session, activity?.state);
    setSessionActive(session.id, active);
    if (!isExited && session.backendSessionId && !isStandbyBackendSessionId(session.backendSessionId)) {
      if (autoResumeKeyRef.current !== null) {
        setSessionSleeping(session.id, false);
        autoResumeKeyRef.current = null;
      }
      autoResumeRetryCountRef.current = 0;
      if (autoResumeRetryTimerRef.current !== null) {
        clearTimeout(autoResumeRetryTimerRef.current);
        autoResumeRetryTimerRef.current = null;
      }
    }
    return () => setSessionActive(session.id, false);
  }, [active, activity?.state, isExited, session]);

  useEffect(() => {
    if (!active || !isRemoteGone) return;
    const wake = () => {
      if (!mountedRef.current) return;
      if (autoResumeRetryTimerRef.current === null && autoResumeKeyRef.current !== null) return;
      if (autoResumeRetryTimerRef.current !== null) {
        clearTimeout(autoResumeRetryTimerRef.current);
        autoResumeRetryTimerRef.current = null;
      }
      autoResumeKeyRef.current = null;
      autoResumeRetryCountRef.current = 0;
      setAutoResumeRetryTick((n) => n + 1);
    };
    const pairedStartup = isPairedWorkspaceId(session.workspaceId)
      ? resolvePairedStartup(session.workspaceId)
      : null;
    const pairedHostId = pairedStartup?.kind === "pairedDaemon" ? pairedStartup.hostId : null;
    let lastReachability: ReachabilityState | undefined = pairedHostId
      ? getPairedHostReachability(pairedHostId).entry?.state
      : undefined;
    const unsubscribeReachability = pairedHostId
      ? subscribePairedHostReachability(() => {
        const nextState = getPairedHostReachability(pairedHostId).entry?.state;
        const prev = lastReachability;
        lastReachability = nextState;
        if (nextState === "online" && prev !== "online") {
          wake();
        }
      })
      : () => {};
    const eventTarget = typeof window === "undefined" ? null : window;
    eventTarget?.addEventListener("online", wake);
    return () => {
      unsubscribeReachability();
      eventTarget?.removeEventListener("online", wake);
    };
  }, [active, isRemoteGone, session.workspaceId]);

  // The gate both the status bar and the lazy-restore effect below use, declared first so the
  // effect's dependency list can name it.
  const canReplaceShell = canReplaceShellSession(session);
  // An agent pane whose conversation was never captured has nothing to resume. Leaving it
  // dead lost the pane after a crash; it gets its shell back in the same cwd instead (the agent
  // label goes, because no conversation can come back with it). A pane that does hold a
  // conversation but cannot resume it right now (a conflict, a pending claim) is left alone.
  const resumesConversation = isAgentSession &&
    (affordance.canReconnect || Boolean(session.providerSession || session.agentSessionId));
  // A lazily restored pane beside the focused one: the effect below starts it once it is selected.
  const startsOnFocus = isStandby && !active && !splitIntent && !isPending && !replacementError && !isRecoveryBlocked && !isRecoveryExited &&
    sleepingSessionIds.has(session.id) && !isSessionAutoResumeHeld(session.id) &&
    (resumesConversation ? affordance.canReconnect && Boolean(onReconnect) : canReplaceShell && Boolean(onOpenNewShell));

  useEffect(() => {
    // Lazy restore: only the pane the user is looking at may start its shell. A hidden tab
    // stays asleep until it becomes active, so restoring a workspace spawns nothing unseen.
    const confirmedAgentExit = isAgentSession && isRecoveryExited && session.backendSessionId === null;
    // The daemon answered, more than once, that it holds no such session: the daemon that owned it
    // is gone (a machine crash or power loss with no pre-boot proof, e.g. a save without an epoch).
    // That is the same fact the pre-boot restore acts on, so the pane takes the same path: the
    // focused shell starts again in its cwd, instead of sitting "exited" until the user notices.
    // An affirmative exit (the shell itself ended) is not this and stays exited.
    const confirmedShellAbsent = !isAgentSession && isRecoveryExited && session.backendSessionId === null &&
      session.backendUnavailableReason === "absent";
    const restartable = confirmedAgentExit || confirmedShellAbsent;
    if (!active || splitIntent || !isExited || isPending || isRecoveryBlocked || (isRecoveryExited && !restartable) || isSshSession || !(isSessionSleeping(session.id) || isRemoteGone || restartable) || isSessionAutoResumeHeld(session.id)) return;
    // The owner restores this pane; only waking a sleeping one stays with the client.
    if (isOwnerManagedPane(session) && !isSessionSleeping(session.id)) return;
    const key = `${session.id}:${session.backendSessionId ?? "none"}`;
    if (autoResumeKeyRef.current === key) return;

    const scheduleTransientAutoResumeRetry = (error: unknown) => {
      if (
        !mountedRef.current ||
        activeAutoResumeKeyRef.current !== key ||
        !isRemoteGone ||
        !isTransientRemoteReconnectError(error)
      ) {
        return;
      }
      if (autoResumeRetryTimerRef.current !== null) {
        clearTimeout(autoResumeRetryTimerRef.current);
      }
      const delay = TRANSIENT_AUTO_RESUME_RETRY_DELAYS_MS[
        Math.min(autoResumeRetryCountRef.current, TRANSIENT_AUTO_RESUME_RETRY_DELAYS_MS.length - 1)
      ];
      autoResumeRetryCountRef.current += 1;
      autoResumeRetryTimerRef.current = setTimeout(() => {
        autoResumeRetryTimerRef.current = null;
        if (!mountedRef.current || activeAutoResumeKeyRef.current !== key) return;
        autoResumeKeyRef.current = null;
        setAutoResumeRetryTick((n) => n + 1);
      }, delay);
    };

    if (resumesConversation) {
      if (!affordance.canReconnect || !onReconnect) return;
      autoResumeKeyRef.current = key;
      setPendingLocal(true);
      setReplacementError(null);
      void Promise.resolve(onReconnect(session.id))
        .then(() => {
          if (!mountedRef.current || activeAutoResumeKeyRef.current !== key) return;
          autoResumeRetryCountRef.current = 0;
          setSessionSleeping(session.id, false);
        })
        .catch((error) => {
          if (!mountedRef.current || activeAutoResumeKeyRef.current !== key) return;
          setReplacementError(plainError(error, "Couldn't reconnect this session."));
          scheduleTransientAutoResumeRetry(error);
        })
        .finally(() => {
          // Success rebinds the pane to a new backend id, so this must not depend on the key.
          if (mountedRef.current) setPendingLocal(false);
        });
      return;
    }
    if (!onOpenNewShell || !canReplaceShell) return;
    autoResumeKeyRef.current = key;
    setPendingLocal(true);
    setReplacementError(null);
    void Promise.resolve(onOpenNewShell(session.id))
      .then(() => {
        if (!mountedRef.current || activeAutoResumeKeyRef.current !== key) return;
        autoResumeRetryCountRef.current = 0;
        setSessionSleeping(session.id, false);
      })
      .catch((error) => {
        if (!mountedRef.current || activeAutoResumeKeyRef.current !== key) return;
        showReplacementFailure(error);
        scheduleTransientAutoResumeRetry(error);
      })
      .finally(() => {
        if (mountedRef.current) setPendingLocal(false);
      });
  }, [active, affordance.canReconnect, autoResumeRetryTick, canReplaceShell, isAgentSession, isExited, isPending, isRecoveryBlocked, isRecoveryExited, isRemoteGone, isSshSession, onOpenNewShell, onReconnect, resumesConversation, session.backendSessionId, session.backendUnavailableReason, session.id, session.reconnectLifecycle, session.continuity]);

  const splitStatusShown = Boolean(splitIntent && session.reconnectLifecycle !== "idle");
  const [graceElapsed, setGraceElapsed] = useState(false);
  useEffect(() => {
    if (!isTransientOutage) {
      setGraceElapsed(false);
      return;
    }
    const timer = setTimeout(() => setGraceElapsed(true), OUTAGE_NOTICE_GRACE_MS);
    return () => clearTimeout(timer);
  }, [isTransientOutage]);
  const statusBarHidden = isExited && isTransientOutage && !graceElapsed;
  useEffect(() => {
    if (isLiveSession) {
      setSeenLiveKey((prev) => (prev === liveOutageKey ? prev : liveOutageKey));
    } else if (seenLiveKey !== null && (seenLiveKey !== liveOutageKey || (isExited && !statusBarHidden))) {
      setSeenLiveKey(null);
    }
  }, [isExited, isLiveSession, liveOutageKey, seenLiveKey, statusBarHidden]);
  // Every connection or exit state docks on the same edge, so moving from "reconnecting" to a final
  // state never makes the bar jump across the pane.
  const statusBarEdge = "top" as const;
  const topDocked = isExited;
  useEffect(() => {
    setExitedAt(isExited ? Date.now() : null);
  }, [isExited]);
  // An outage counts from its first observation so blocked states can say how long the pane has been down.
  const outageStartedAt = isRecoveryBlocked ? exitedAt : null;
  // The elapsed-outage clock only matters while someone can read it.
  const pageHidden = usePageHidden();
  useEffect(() => {
    if (outageStartedAt === null || statusBarHidden || pageHidden) return;
    setNow(Date.now());
    const timer = setInterval(() => setNow(Date.now()), 1000);
    return () => clearInterval(timer);
  }, [outageStartedAt, statusBarHidden, pageHidden]);
  const outageElapsed = outageStartedAt === null ? null : formatOutageDuration(now - outageStartedAt);
  // The setup command of a new worktree was typed into this shell; nothing reports when it ends,
  // so the note stays until the user dismisses it or another state takes the bar.
  const [setupNoteDismissed, setSetupNoteDismissed] = useState(false);
  const setupNoteShown = Boolean(session.setupCommand) && !setupNoteDismissed && !splitStatusShown && !isExited && !isSuspended;
  const statusBarShown = (splitStatusShown || isExited || isSuspended || setupNoteShown) && !statusBarHidden;
  useLayoutEffect(() => {
    const bar = statusBarRef.current;
    if (!statusBarShown || !bar) {
      setStatusBarHeight((prev) => (prev === 0 ? prev : 0));
      return;
    }
    const measureHeight = () => {
      // The hint is only worth a place beside the button it stands for, never a line of its own.
      const hint = enterHintRef.current;
      if (hint) {
        hint.style.display = "";
        const button = hint.previousElementSibling?.getBoundingClientRect();
        if (button && button.height > 0 && hint.getBoundingClientRect().top >= button.bottom) hint.style.display = "none";
      }
      const next = Math.ceil(bar.getBoundingClientRect().height);
      setStatusBarHeight((prev) => (prev === next ? prev : next));
    };
    measureHeight();
    if (typeof ResizeObserver === "undefined") return;
    const observer = new ResizeObserver(measureHeight);
    observer.observe(bar);
    return () => {
      observer.disconnect();
    };
  }, [statusBarShown, splitStatusShown, isExited, isSuspended, setupNoteShown, statusBarHasAction]);

  const continuityNotice = paneContinuityNotice(session);
  const paneEnded = session.lifecycle === "exited" && isPaneEnded(session.continuity);
  const unsavedNotice = session.lifecycle !== "exited" && isPaneUnsaved(session.continuity) && !isPaneRestoring(session);
  const canRetryRestore = paneEnded && canRetryPane(session.continuity);
  const retryablePaneId = canRetryRestore &&
    (!isRemoteWorkspaceId(session.workspaceId) || isPendingSshSessionId(localPaneSessionId(session))) &&
    !isPairedWorkspaceId(session.workspaceId)
    ? localPaneSessionId(session)
    : null;
  const retryPane = retryablePaneId
    ? () => retryLocalPaneRestore(retryablePaneId)
    : canRetryRestore && isPairedWorkspaceId(session.workspaceId) ? pairedPaneRetry(session) : null;

  // One top bar: while the status bar is on screen, a restore notice and its Retry are part of it.
  const restoreNoticeInBar = paneEnded && isExited && !statusBarHidden;
  const restoreInBar = restoreNoticeInBar && retryPane !== null;
  const enterHint = isPending || isTransientOutage || isReconnectingOutage || !statusBarHasAction || holder ? null : (
    <kbd ref={enterHintRef} aria-hidden="true" className="hidden shrink-0 rounded border border-border px-1 font-mono text-[10px] text-muted-foreground sm:inline">
      Enter
    </kbd>
  );

  const hasOnReconnect = Boolean(onReconnect);
  const hasOnOpenNewShell = Boolean(onOpenNewShell);
  const hasContinuationModes = Boolean(continuationModes && continuationModes.length > 0);
  useLayoutEffect(() => {
    const bar = statusBarRef.current;
    if (!statusBarShown || !bar) {
      setStatusBarHasAction((prev) => (prev ? false : prev));
      return;
    }
    const next = bar.querySelector("button:not(:disabled)") !== null;
    setStatusBarHasAction((prev) => (prev === next ? prev : next));
  }, [
    statusBarShown,
    splitStatusShown,
    splitPending,
    isExited,
    isSuspended,
    isPending,
    pendingLocal,
    isSshSession,
    isSshReconnecting,
    isSshExpired,
    isSshLegacyLost,
    isAgentSession,
    isLocalReconnecting,
    isConnectionLost,
    isStandbyShell,
    isRecoveryBlocked,
    isRecoveryExited,
    offersStartRetry,
    canRetryRecovery,
    canReattach,
    canReplaceShell,
    affordance.canReconnect,
    hasOnReconnect,
    hasOnOpenNewShell,
    hasContinuationModes,
    continuationHeld,
    restoreInBar,
  ]);

  if (isRemoteWorkspaceId(session.workspaceId) && !session.backendSessionId && (session.reconnectLifecycle === "spawning" || session.lifecycle === "working")) {
    return (
      <div data-testid="ssh-terminal-spawning" role="status" className="flex h-full items-center justify-center p-6 text-center text-sm text-muted-foreground">
        <div className="flex flex-col items-center gap-2">
          <span className="inline-block size-4 animate-spin rounded-full border-2 border-primary border-t-transparent" />
          <h2 className="font-medium text-foreground">{sshInstallTitle(sshInstallPhase) ?? "Connecting to remote terminal..."}</h2>
          <p>Establishing remote terminal session.</p>
        </div>
      </div>
    );
  }

  // If the native paired proxy session has not been established or expired,
  // do not mount local path/PTY tooling or offer SSH/agent respawn.
  if (isPairedWorkspaceId(session.workspaceId) && (!session.backendSessionId || session.remoteConnectionState === "expired")) {
    if (session.reconnectLifecycle === "spawning" || session.lifecycle === "working") {
      return (
        <div data-testid="paired-terminal-spawning" role="status" className="flex h-full items-center justify-center p-6 text-center text-sm text-muted-foreground">
          <div className="flex flex-col items-center gap-2">
            <span className="inline-block size-4 animate-spin rounded-full border-2 border-primary border-t-transparent" />
            <h2 className="font-medium text-foreground">Connecting to paired terminal...</h2>
            <p>Connecting to that computer's background service.</p>
          </div>
        </div>
      );
    }
    if (!pairedMachineFeaturesEnabled || !onOpenNewShell) {
      if (isPairedMachineUnreachable) {
        return (
          <div data-testid="paired-terminal-unavailable" role="status" className="flex h-full items-center justify-center p-6 text-center text-sm text-muted-foreground">
            <div className="flex items-center gap-2">
              <Loader2 className="size-4 animate-spin text-muted-foreground motion-reduce:animate-none" aria-hidden="true" />
              <span>Reconnecting...</span>
            </div>
          </div>
        );
      }
      return (
        <div data-testid="paired-terminal-unavailable" role="status" className="flex h-full items-center justify-center p-6 text-center text-sm text-muted-foreground">
          <div className="flex max-w-md flex-col items-center gap-2">
            <h2 className="font-medium text-foreground">Remote session ended</h2>
            <p>That computer reported that this session ended.</p>
            {continuityNotice && <p data-testid="pane-continuity-notice">{continuityNotice}</p>}
            <div className="mt-2 flex flex-wrap justify-center gap-2">
              <Button type="button" size="sm" variant="ghost" onClick={() => openSettingsSection("remote")} className="h-7 text-[11px]">
                <Settings2 className="size-3.5" aria-hidden="true" />
                <span>Machine settings</span>
              </Button>
            </div>
          </div>
        </div>
      );
    }
  }

  return (
    <div
      data-testid="terminal-pane-surface"
      className="relative h-full w-full min-h-0 min-w-0 overflow-hidden"
      onKeyDownCapture={(event) => {
        // Enter in an exited or disconnected pane runs the bar's primary action (its first enabled
        // button), so recovery never needs the mouse. A live or still-reconnecting pane keeps Enter.
        // A pane another device just took ignores it: Enter typed for the shell must not take it back.
        if (!active || !isExited || holder || isPending || isReconnectingOutage || statusBarHidden) return;
        if (event.key !== "Enter" || event.shiftKey || event.altKey || event.ctrlKey || event.metaKey || event.nativeEvent.isComposing) return;
        const bar = statusBarRef.current;
        if (!bar || bar.contains(event.target as Node)) return;
        // A pane that can still be restored offers Enter to Retry only: while that runs, no other button
        // may replace the pane.
        const primary = bar.querySelector<HTMLButtonElement>(restoreInBar ? "[data-pane-restore] button" : "button:not(:disabled)");
        if (!primary || primary.disabled) return;
        event.preventDefault();
        event.stopPropagation();
        primary.click();
      }}
    >
      {advancedFeatures ? (
        <DagPaneBadge
          projectPath={session.worktreePath ?? session.cwd}
          workspaceId={session.workspaceId}
          paneId={session.id}
          providerSessionId={session.providerSession?.id ?? null}
          sessions={sessions}
          agentPresent={activity?.isAgent === true}
          agentWorking={activity?.isAgent === true && activity.state === "working"}
        />
      ) : null}
      {paneEnded && !restoreNoticeInBar ? (
        <div role="status" data-testid="pane-restore-failed" className="absolute inset-x-0 top-0 z-20 flex items-center gap-2 border-b border-border bg-card px-3 py-1.5 text-[12px] text-muted-foreground">
          <span className="min-w-0 flex-1">{continuityNotice}</span>
          {retryPane ? <PaneRetryButton key={session.id} retry={retryPane} /> : null}
        </div>
      ) : null}
      {isRestoring && (!isExited || statusBarHidden) ? (
        <div role="status" data-testid="pane-restoring" className="pointer-events-none absolute inset-x-0 top-0 z-20 flex items-center gap-2 border-b border-border bg-card px-3 py-1.5 text-[12px] text-muted-foreground">
          <Loader2 className="size-3.5 shrink-0 animate-spin motion-reduce:animate-none" aria-hidden="true" />
          <span>{continuityNotice}</span>
        </div>
      ) : null}
      {unsavedNotice ? (
        <div
          role="status"
          data-testid="pane-not-saved"
          className="absolute inset-x-0 z-10 truncate border-b border-border bg-card px-3 text-[12px] leading-[27px] text-muted-foreground"
          style={{ top: dockSearch ? TERMINAL_SEARCH_DOCK_HEIGHT : 0, height: UNSAVED_NOTICE_HEIGHT }}
        >
          {continuityNotice}
        </div>
      ) : null}
      {activeUsageLimitPause ? (
        <UsageLimitPausePill
          pause={activeUsageLimitPause}
          globalAutoResumeEnabled={globalAutoResumeOnLimitReset}
          topOffset={
            (dockSearch ? TERMINAL_SEARCH_DOCK_HEIGHT : 0) +
            (unsavedNotice ? UNSAVED_NOTICE_HEIGHT : 0)
          }
          onToggleSessionAutoResume={(enabled) => {
            usageLimitPauseStore.toggleSessionAutoResume(session.id, enabled);
          }}
          onCancel={() => {
            usageLimitPauseStore.cancelPause(session.id);
          }}
        />
      ) : null}
      <div
        data-testid="terminal-native-viewport"
        className="absolute inset-x-0 bottom-0 min-h-0 min-w-0"
        style={{
          top: (dockSearch ? TERMINAL_SEARCH_DOCK_HEIGHT : 0) + (topDocked ? statusBarHeight : 0)
            + (unsavedNotice ? UNSAVED_NOTICE_HEIGHT : 0)
            + (activeUsageLimitPause ? USAGE_LIMIT_PILL_HEIGHT : 0),
          bottom: topDocked ? 0 : statusBarHeight,
        }}
      >
        {nativeRendererUnavailable && session.backendSessionId && !isStandbyBackendSessionId(session.backendSessionId) ? (
          <CompatibilityTerminal backendSessionId={session.backendSessionId} />
        ) : <NativeTerminalPane
          hostId={hostId}
          sessionId={session.id}
          session={session}
          splitAttempt={splitIntent ? { frontendSessionId: session.id, generation: splitIntent.generation } : undefined}
          active={inputActive}
          activity={activity}
          needsAttention={needsAttention}
          paneContextActions={paneContextActions}
          onRefreshSessionIdentity={onRefreshSessionIdentity}
          onBackendSessionUnavailable={(backendSessionId, reason, bindingKey) => {
            onBackendSessionUnavailable?.(session.id, backendSessionId, reason, bindingKey);
          }}
        />}
      </div>
      {splitIntent && session.reconnectLifecycle !== "idle" ? (
        <div
          role={splitPending ? "status" : undefined}
          ref={statusBarRef}
          data-testid="local-split-status"
          data-pane-status-bar="docked"
          className="absolute inset-x-0 bottom-0 z-20 border-t border-border bg-card px-3 py-1.5 text-left"
        >
          <div className="flex min-w-0 flex-wrap items-center gap-x-2.5 gap-y-1">
            <h2 className="shrink-0 whitespace-nowrap text-[12px] font-medium text-foreground">
              {splitPending
                ? session.backendSessionId
                  ? "Connecting to shell..."
                  : "Starting shell..."
                : session.backendSessionId
                  ? "Connection failed"
                  : "Shell startup unconfirmed"}
            </h2>
            {!splitPending ? (
              <>
                <ErrorNote
                  error={
                    replacementError ??
                    (session.reconnectError
                      ? plainError(session.reconnectError, "Couldn't start this shell.")
                      : "Startup was not confirmed.")
                  }
                />
                <div className="ml-auto flex gap-2">
                  <Button
                    onClick={() =>
                      void retryLocalSplit(session.id).catch((error) =>
                        setReplacementError(plainError(error, "Couldn't start this shell.")),
                      )
                    }
                  >
                    Retry
                  </Button>
                  <Button
                    variant="outline"
                    onClick={() =>
                      void cancelLocalSplit(session.id).catch((error) =>
                        setReplacementError(plainError(error, "Couldn't cancel starting this shell.")),
                      )
                    }
                  >
                    Cancel
                  </Button>
                </div>
              </>
            ) : null}
          </div>
        </div>
      ) : null}
      {setupNoteShown ? (
        <div
          role="status"
          ref={statusBarRef}
          data-testid="worktree-setup-note"
          data-pane-status-bar="docked"
          className="absolute inset-x-0 bottom-0 z-20 border-t border-border bg-card px-3 py-1.5 text-left"
        >
          <div className="flex min-w-0 items-center gap-x-2.5">
            <h2 className="shrink-0 whitespace-nowrap text-[12px] font-medium text-foreground">Setup running</h2>
            <code className="min-w-0 truncate text-[12px] text-muted-foreground">{session.setupCommand}</code>
            <Button
              size="sm"
              variant="ghost"
              className="ml-auto h-7 shrink-0 text-[11px]"
              onClick={() => setSetupNoteDismissed(true)}
            >
              Dismiss
            </Button>
          </div>
        </div>
      ) : null}
      {searchOpen ? (
        <TerminalSearchOverlay
          docked={dockSearch}
          sessionId={session.backendSessionId ?? session.id}
          onClose={onCloseSearch ?? (() => undefined)}
        />
      ) : null}
      {isSuspended ? (
        <div
          role="button"
          tabIndex={0}
          data-testid="terminal-suspended-overlay"
          onClick={handleResume}
          onKeyDown={(e) => {
            if (e.key === "Enter" || e.key === " ") {
              e.preventDefault();
              handleResume();
            }
          }}
          ref={statusBarRef}
          data-pane-status-bar="docked"
          className="absolute inset-x-0 bottom-0 z-20 cursor-pointer select-none border-t border-border bg-card px-3 py-1.5 text-left"
        >
          <div className="flex min-w-0 flex-wrap items-center gap-x-2.5 gap-y-1">
            <h2 className="shrink-0 whitespace-nowrap text-[12px] font-medium text-foreground">Suspended</h2>
            <p className="text-[12px] text-muted-foreground">
              {getDaemonSuspension(session.id)?.suspensionSource ?? "Stop source unconfirmed"}
            </p>
            <div className="ml-auto">
              <Button size="sm" className="h-7 shrink-0 text-[11px]" onClick={(e) => { e.stopPropagation(); handleResume(); }}>
                Resume
              </Button>
            </div>
          </div>
        </div>
      ) : null}
      {isExited ? (
        <div
          role="region"
          aria-labelledby={titleId}
          aria-describedby={plainDescription && hasErrorDescription ? descId : undefined}
          ref={statusBarRef}
          data-testid="terminal-pane-overlay"
          data-pane-state={paneState}
          data-paired={isPairedSession ? "true" : "false"}
          data-pane-status-bar={statusBarHidden ? "pending" : "docked"}
          data-pane-status-edge={statusBarEdge}
          aria-keyshortcuts={isPending || isReconnectingOutage || statusBarHidden || !statusBarHasAction || holder ? undefined : "Enter"}
          style={topDocked ? { top: dockSearch ? TERMINAL_SEARCH_DOCK_HEIGHT : 0 } : undefined}
          className={cn(
            "absolute inset-x-0 z-20 border-border bg-card px-3 py-1.5 text-left",
            // The pane toolbar (h-5) appears over the pane's top edge; keep the text and actions below it.
            topDocked ? cn("border-b", !dockSearch && "pt-[26px]") : "bottom-0 border-t",
            statusBarHidden && "sr-only",
          )}
        >
          <div className="flex min-w-0 flex-wrap items-center gap-x-2.5 gap-y-1">
            {restoreNoticeInBar ? (
              // First in the bar, so that Retry is what Enter runs.
              <div role="status" data-testid="pane-restore-failed" data-pane-restore="" className="flex min-w-0 basis-full flex-wrap items-center gap-2 text-[12px] text-muted-foreground">
                <span className="min-w-0 flex-1">{continuityNotice}</span>
                {retryPane ? <PaneRetryButton key={session.id} retry={retryPane} /> : null}
                {restoreInBar ? enterHint : null}
              </div>
            ) : null}
            {isAgentSession ? (
              <div className="flex size-6 shrink-0 items-center justify-center rounded-md bg-muted/60">
                {logo ? (
                  <img
                    src={logo}
                    alt=""
                    className={cn("size-4", isMonochrome && "agent-tab-logo--monochrome")}
                  />
                ) : (
                  <TerminalSquare className="size-4 text-muted-foreground" aria-hidden="true" />
                )}
              </div>
            ) : (
              <div className="flex size-6 shrink-0 items-center justify-center rounded-md bg-muted/60">
                <TerminalSquare className="size-4 text-muted-foreground" aria-hidden="true" />
              </div>
            )}

            <h2 id={titleId} className="min-w-[4rem] shrink-0 text-[12px] font-medium text-foreground">
              {isConnectionLost
                ? isRestoring
                  ? continuityNotice
                  : isSshSession
                  ? sshInstallTitle(sshInstallPhase) ?? "Reconnecting..."
                  : session.reconnectLifecycle === "spawning" || session.reconnectLifecycle === "binding"
                    ? "Starting shell..."
                    : "Reconnecting..."
                : isStartFailed
                ? pendingLocal
                  ? sshInstallTitle(sshInstallPhase) ?? (isSshSession ? "Starting remote session..." : "Starting session...")
                  : recoveryState?.reason === TERMINAL_UNCONFIRMED ? "Terminal not open"
                  : isSshSession ? "Couldn't start remote session" : "Couldn't start session"
                : holder || openElsewhere
                ? `Open on ${holder ?? "another device"}`
                : isSshSession
                ? isRecoveryBlocked
                  ? "Session recovery blocked"
                  : isRecoveryExited
                    ? "Remote session exited"
                    : isSshRestoreFailed
                      ? "Session can't be restored"
                      : isSshExpired
                        ? "Remote session ended"
                        : "Session can't be restored"
                : isRecoveryBlocked
                  ? "Session recovery blocked"
                  : isStandbyShell
                  ? replacementError
                    ? "Couldn't start shell"
                    : isPending
                      ? "Starting shell..."
                      : startsOnFocus
                        ? "Shell ready"
                        : "Shell not running"
                  : isPairedEnded
                    ? "Remote session ended"
                  : isAgentSession && isPending
                    ? resumesConversation ? "Resuming session..." : "Starting shell..."
                  : startsOnFocus
                    ? resumesConversation ? "Session saved" : "Shell ready"
                  : session.exitReason
                    ? exitReasonCopy("Shell", session.exitReason, session.exitCode)
                  : isAgentSession
                    ? "Connection lost"
                    : isPairedSession && !isRecoveryExited
                      ? "Connection lost"
                    : exitReasonCopy("Shell", null, session.exitCode)}
            </h2>

            {outageElapsed !== null && !isConnectionLost && !holder && !openElsewhere ? (
              <span data-testid="terminal-pane-outage-elapsed" className="min-w-0 text-[12px] tabular-nums text-muted-foreground">
                {`down ${outageElapsed}`}
              </span>
            ) : null}

            {exitedAt !== null && !isRecoverableOutage && !isRecoveryBlocked && !startsOnFocus && !(isStandby && isPending) ? (
              <time dateTime={new Date(exitedAt).toISOString()} className="min-w-0 truncate text-[12px] tabular-nums text-muted-foreground">
                {new Date(exitedAt).toLocaleTimeString("en-US", { hour: "2-digit", minute: "2-digit" })}
              </time>
            ) : null}

            {isAgentSession && !isConnectionLost ? (
              <p className="min-w-0 break-words text-[12px] text-muted-foreground">{agentName}</p>
            ) : null}

            {startsOnFocus && !isConnectionLost ? (
              <p className="min-w-0 break-words text-[12px] text-muted-foreground">
                {resumesConversation ? "Resumes when you select this pane." : "Starts when you select this pane."}
              </p>
            ) : null}

            {replacementError && !isConnectionLost ? (
              <ErrorNote error={replacementError} className="text-[12px]" />
            ) : plainDescription ? (
              <p id={descId} className="min-w-0 break-words text-[12px] text-muted-foreground" title={errorDescriptionCode ?? undefined}>
                {plainDescription}
              </p>
            ) : null}

            {replacementError && !isConnectionLost && replacementError.text === heldError && onOpenNewShell ? (
              <Button
                type="button"
                size="sm"
                variant="ghost"
                disabled={pendingLocal}
                onClick={() => void openShell(true)}
                className="h-7 shrink-0 text-[11px]"
              >
                <span>Start a new shell</span>
              </Button>
            ) : null}

            {isConnectionLost ? (
              <div className="ml-auto flex min-w-0 max-w-full flex-wrap items-center justify-end gap-2">
                <div role="status" className="flex min-w-0 items-center gap-2 text-[12px] text-muted-foreground">
                  <Loader2 className="size-4 animate-spin text-muted-foreground motion-reduce:animate-none" aria-hidden="true" />
                </div>
                {onOpenNewShell && (isSshSession || canReplaceShellSession(session)) ? (
                  <Button
                    type="button"
                    size="sm"
                    variant="ghost"
                    disabled={pendingLocal}
                    aria-label={confirmReplace ? "Confirm replacing running session" : "Open new shell"}
                    onClick={handleOpenNewShell}
                    className="h-7 shrink-0 text-[11px]"
                  >
                    <span>{confirmReplace ? "Replace session" : "Open new shell"}</span>
                  </Button>
                ) : null}
              </div>
            ) : offersStartRetry ? (
              onOpenNewShell && canReplaceShell ? (
                <Button
                  type="button"
                  size="sm"
                  variant="secondary"
                  disabled={isPending}
                  aria-busy={isPending}
                  onClick={handleOpenNewShell}
                  className="ml-auto h-7 shrink-0 text-[11px]"
                >
                  {isPending ? <Loader2 className="size-3.5 animate-spin motion-reduce:animate-none" aria-hidden="true" /> : null}
                  <span>{!isAgentSession ? "Retry" : isSshSession ? "Reconnect or open shell" : "Open new shell"}</span>
                </Button>
              ) : null
            ) : isSshSession && !holder ? (
              <div className="ml-auto flex min-w-0 max-w-full flex-wrap items-center justify-end gap-2">
                {isRecoveryBlocked ? (
                  <>
                    {openElsewhere && retryState !== "failed" ? null : (
                      <p role="status" className="min-w-0 break-words text-[12px] text-muted-foreground" title={blockedReasonCode ?? undefined}>{blockedReasonText}</p>
                    )}
                    <div className="flex shrink-0 items-center gap-2">
                      {canRetryRecovery ? (
                        <Button
                          type="button"
                          size="sm"
                          variant="secondary"
                          disabled={isPending || retryState === "checking"}
                          aria-busy={isPending || retryState === "checking"}
                          aria-label="Retry session recovery"
                          onClick={handleReconnect}
                          className="h-7 shrink-0 text-[11px]"
                        >
                          {retryState === "checking"
                            ? <Loader2 className="size-3.5 animate-spin motion-reduce:animate-none" aria-hidden="true" />
                            : <RefreshCw className="size-3.5" aria-hidden="true" />}
                          <span>{retryState === "checking" ? "Checking..." : "Retry"}</span>
                        </Button>
                      ) : null}
                      {machineSettingsButton}
                      {onOpenNewShell && canReplaceShellSession(session) ? (
                        <Button
                          type="button"
                          size="sm"
                          variant={canRetryRecovery ? "ghost" : "secondary"}
                          disabled={isPending}
                          aria-label={confirmReplace ? "Confirm replacing running session" : "Open new shell"}
                          onClick={handleOpenNewShell}
                          className="h-7 shrink-0 text-[11px]"
                        >
                          <span>{confirmReplace ? "Replace session" : "Open new shell"}</span>
                        </Button>
                      ) : null}
                    </div>
                  </>
                ) : isRecoveryExited ? (
                  <>
                    <p role="status" className="min-w-0 break-words text-[12px] text-muted-foreground">This session ended on that computer.</p>
                    {onOpenNewShell && (canReplaceShellSession(session) || session.backendSessionId === null) ? (
                      <Button
                        type="button"
                        size="sm"
                        variant="secondary"
                        disabled={pendingLocal}
                        aria-label={confirmReplace ? "Confirm replacing running session" : "Open new shell"}
                        onClick={handleOpenNewShell}
                        className="h-7 shrink-0 text-[11px]"
                      >
                        <span>{confirmReplace ? "Replace session" : "Open new shell"}</span>
                      </Button>
                    ) : null}
                  </>
                ) : isSshExpired ? (
                  <>
                    {isSshRestoreFailed ? null : (
                      <p className="min-w-0 break-words text-[12px] text-muted-foreground">
                        The process is no longer running on that computer.
                      </p>
                    )}
                    {onOpenNewShell ? (
                      <Button
                        type="button"
                        size="sm"
                        variant="secondary"
                        disabled={pendingLocal}
                        aria-label={confirmReplace ? "Confirm replacing running session" : "Open new shell"}
                        onClick={handleOpenNewShell}
                        className="h-7 shrink-0 text-[11px]"
                      >
                        <span>{confirmReplace ? "Replace session" : "Open new shell"}</span>
                      </Button>
                    ) : null}
                  </>
                ) : isSshLegacyLost ? (
                  <>
                    <p className="min-w-0 break-words text-[12px] text-muted-foreground">
                      It was started by an older Ferryx version that can't reattach to it.
                    </p>
                    {onOpenNewShell ? (
                      <Button
                        type="button"
                        size="sm"
                        variant="secondary"
                        disabled={pendingLocal}
                        aria-label={confirmReplace ? "Confirm replacing running session" : "Open new shell"}
                        onClick={handleOpenNewShell}
                        className="h-7 shrink-0 text-[11px]"
                      >
                        <span>{confirmReplace ? "Replace session" : "Open new shell"}</span>
                      </Button>
                    ) : null}
                  </>
                ) : null}
              </div>
            ) : holder ? (
              <div className="ml-auto flex min-w-0 max-w-full flex-wrap items-center justify-end gap-2">
                <Button
                  type="button"
                  size="sm"
                  variant="secondary"
                  disabled={!onRefreshSessionIdentity || retryState === "checking"}
                  aria-busy={retryState === "checking"}
                  onClick={() => { if (onRefreshSessionIdentity) refreshIdentity(onRefreshSessionIdentity, true); }}
                  className="h-7 shrink-0 text-[11px]"
                >
                  {retryState === "checking" ? <Loader2 className="size-3.5 animate-spin motion-reduce:animate-none" aria-hidden="true" /> : null}
                  <span>Use here</span>
                </Button>
              </div>
            ) : isAgentSession ? (
              <div className="ml-auto flex min-w-0 max-w-full flex-wrap items-center justify-end gap-2">
                {isRecoveryBlocked ? (
                  <>
                    <p role="status" className="min-w-0 break-words text-[12px] text-muted-foreground" title={blockedReasonCode ?? undefined}>{blockedReasonText}</p>
                    <div className="flex shrink-0 items-center gap-2">
                      {canRetryRecovery ? (
                        <Button
                          type="button"
                          size="sm"
                          variant="secondary"
                          disabled={isPending || retryState === "checking"}
                          aria-busy={isPending || retryState === "checking"}
                          aria-label="Retry session recovery"
                          onClick={handleReconnect}
                          className="h-7 shrink-0 text-[11px]"
                        >
                          {retryState === "checking"
                            ? <Loader2 className="size-3.5 animate-spin motion-reduce:animate-none" aria-hidden="true" />
                            : <RefreshCw className="size-3.5" aria-hidden="true" />}
                          <span>{retryState === "checking" ? "Checking..." : "Retry"}</span>
                        </Button>
                      ) : null}
                      {machineSettingsButton}
                      {onOpenNewShell && canReplaceShellSession(session) ? (
                        <Button
                          type="button"
                          size="sm"
                          variant={canRetryRecovery ? "ghost" : "secondary"}
                          disabled={isPending}
                          aria-label={confirmReplace ? "Confirm replacing running session" : "Open new shell"}
                          onClick={handleOpenNewShell}
                          className="h-7 shrink-0 text-[11px]"
                        >
                          <span>{confirmReplace ? "Replace session" : "Open new shell"}</span>
                        </Button>
                      ) : null}
                    </div>
                  </>
                ) : canRetryRecovery || affordance.canReconnect ? (
                  <Button
                    type="button"
                    size="sm"
                    variant="secondary"
                    disabled={isPending}
                    aria-busy={isPending}
                    aria-label={
                      isPending
                        ? `Reconnecting ${agentName} session`
                        : canRetryRecovery || affordance.canRetry
                          ? `Retry ${agentName} session`
                          : `Reconnect ${agentName} session`
                    }
                    onClick={handleReconnect}
                    className="h-7 shrink-0 text-[11px]"
                  >
                    {isPending ? (
                      <>
                        <Loader2 className="size-3.5 animate-spin" aria-hidden="true" />
                        <span>Reconnecting...</span>
                      </>
                    ) : canRetryRecovery || affordance.canRetry ? (
                      <>
                        <RefreshCw className="size-3.5" aria-hidden="true" />
                        <span>Retry</span>
                      </>
                    ) : (
                      <span>Reconnect</span>
                    )}
                  </Button>
                ) : canReattach ? (
                  <Button
                    type="button"
                    size="sm"
                    variant="secondary"
                    disabled={isPending}
                    aria-busy={isPending}
                    aria-label={isPending
                      ? `Reconnecting ${agentName} session`
                      : `Reconnect ${agentName} session`}
                    onClick={handleReconnect}
                    className="h-7 shrink-0 text-[11px]"
                  >
                    {isPending ? (
                      <>
                        <Loader2 className="size-3.5 animate-spin" aria-hidden="true" />
                        <span>Reconnecting...</span>
                      </>
                    ) : (
                      <>
                        <RefreshCw className="size-3.5" aria-hidden="true" />
                        <span>Reconnect</span>
                      </>
                    )}
                  </Button>
                ) : isPending ? (
                  <Button
                    type="button"
                    size="sm"
                    variant="secondary"
                    disabled={true}
                    aria-busy={true}
                    aria-label={`Reconnecting ${agentName} session`}
                    className="h-7 shrink-0 text-[11px]"
                  >
                    <Loader2 className="size-3.5 animate-spin" aria-hidden="true" />
                    <span>Reconnecting...</span>
                  </Button>
                ) : onOpenNewShell && canReplaceShellSession(session) ? (
                  <Button
                    type="button"
                    size="sm"
                    variant="secondary"
                    disabled={isPending}
                    aria-label={confirmReplace ? "Confirm replacing running session" : "Open new shell"}
                    onClick={handleOpenNewShell}
                    className="h-7 shrink-0 text-[11px]"
                  >
                    <span>{confirmReplace ? "Replace session" : "Open new shell"}</span>
                  </Button>
                ) : null}
              </div>
            ) : (
              <div className="ml-auto flex min-w-0 max-w-full flex-wrap items-center justify-end gap-2">
                {isRecoveryBlocked ? (
                  <>
                    <p role="status" className="min-w-0 break-words text-[12px] text-muted-foreground" title={blockedReasonCode ?? undefined}>{blockedReasonText}</p>
                    <div className="flex shrink-0 items-center gap-2">
                      {canRetryRecovery ? (
                        <Button
                          type="button"
                          size="sm"
                          variant="secondary"
                          disabled={isPending || retryState === "checking"}
                          aria-busy={isPending || retryState === "checking"}
                          aria-label="Retry session recovery"
                          onClick={handleReconnect}
                          className="h-7 shrink-0 text-[11px]"
                        >
                          {retryState === "checking"
                            ? <Loader2 className="size-3.5 animate-spin motion-reduce:animate-none" aria-hidden="true" />
                            : <RefreshCw className="size-3.5" aria-hidden="true" />}
                          <span>{retryState === "checking" ? "Checking..." : "Retry"}</span>
                        </Button>
                      ) : null}
                      {machineSettingsButton}
                      {onOpenNewShell && canReplaceShellSession(session) ? (
                        <Button
                          type="button"
                          size="sm"
                          variant={canRetryRecovery ? "ghost" : "secondary"}
                          disabled={isPending}
                          aria-label={confirmReplace ? "Confirm replacing running session" : "Open new shell"}
                          onClick={handleOpenNewShell}
                          className="h-7 shrink-0 text-[11px]"
                        >
                          <span>{confirmReplace ? "Replace session" : "Open new shell"}</span>
                        </Button>
                      ) : null}
                    </div>
                  </>
                ) : isStandbyShell && isPending ? (
                  <div className="flex min-w-0 items-center gap-2 text-[12px] text-muted-foreground">
                    <Loader2 className="size-4 animate-spin text-muted-foreground motion-reduce:animate-none" aria-hidden="true" />
                    <span>Starting a new shell in this directory...</span>
                  </div>
                ) : (
                  <>
                    {canReattach || canRetryRecovery ? (
                      <Button
                        type="button"
                        size="sm"
                        variant="secondary"
                        disabled={isPending}
                        aria-busy={isPending}
                        aria-label={isPending
                          ? "Reconnecting"
                          : canRetryRecovery ? "Retry session recovery" : "Reconnect"}
                        onClick={handleReconnect}
                        className="h-7 shrink-0 text-[11px]"
                      >
                        {isPending ? (
                          <>
                            <Loader2 className="size-3.5 animate-spin motion-reduce:animate-none" aria-hidden="true" />
                            <span>Reconnecting...</span>
                          </>
                        ) : (
                          <>
                            <RefreshCw className="size-3.5" aria-hidden="true" />
                            <span>{canRetryRecovery ? "Retry" : "Reconnect"}</span>
                          </>
                        )}
                      </Button>
                    ) : null}
                    <Button
                      type="button"
                      size="sm"
                      variant={canReattach || canRetryRecovery ? "ghost" : "secondary"}
                      disabled={isPending || !onOpenNewShell || !canReplaceShellSession(session)}
                      aria-label={isStandbyShell
                        ? "Start shell"
                        : confirmReplace
                          ? "Confirm replacing running session"
                          : "Open new shell"}
                      onClick={handleOpenNewShell}
                      className="h-7 shrink-0 text-[11px]"
                    >
                      <span>{isStandbyShell ? "Start shell" : confirmReplace ? "Replace session" : "Open new shell"}</span>
                    </Button>
                  </>
                )}
              </div>
            )}
            {confirmReplace ? (
              <p role="alert" data-testid="terminal-pane-replace-confirm" className="basis-full text-[12px] text-status-warning">
                The current session may still be running. Press Replace session again to start a new shell here and close the old one.
              </p>
            ) : null}
            {restoreInBar ? null : enterHint}
            {holder ? null : (
              <ContinueInNewPaneButtons
                modes={continuationModes}
                onContinue={onContinueInNewPane}
                held={continuationHeld}
              />
            )}
          </div>
        </div>
      ) : null}
    </div>
  );
}
