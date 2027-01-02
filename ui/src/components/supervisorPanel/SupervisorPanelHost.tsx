import { isTauri } from '@tauri-apps/api/core';
import { Ellipsis, PanelRight, Pause, Play } from 'lucide-react';
import { useCallback, useContext, useEffect, useMemo, useRef, useState, useSyncExternalStore, type ReactNode } from 'react';
import { SidebarSupervisorVisibilityContext } from '../sidebar/SidebarView';
import { cn } from '../../lib/cn';
import { withTimeout } from '../../lib/withTimeout';
import { DEFAULT_BOT_ID } from '../../lib/supervisorBots';
import { setSupervisorDecisions } from '../../lib/supervisorMoodStore';

import type { HandOffTarget, PanelActionResult, PanelActions } from '../../lib/supervisorPanel/actions';
import type { PanelEvent, PanelSnapshot, SessionRef } from '../../lib/supervisorPanel/contract';
import { desktopPanelActions } from '../../lib/supervisorPanel/desktopActions';
import { desktopSessionTriagePort } from '../../lib/supervisorPanel/desktopTriagePort';
import { useSessionTriage, type SessionTriagePort } from '../../lib/supervisorPanel/usePanelAttention';
import { applyPanelEvent, buildPanelView } from '../../lib/supervisorPanel/model';
import { legacyGoalsBySession } from '../../lib/supervisorPanel/legacyGoals';
import { loadDesktopTranscriptPage, type TranscriptPageLoader } from '../../lib/supervisorPanel/transcript';
import { sessionTriageChips } from '../../lib/supervisorPanel/triageChips';
import { useTranscript } from '../../lib/supervisorPanel/useTranscript';
import { desktopSupervisorStore, useSupervisor, type SupervisorStore } from '../../lib/supervisor';
import { SupervisorCallButton } from '../supervisor/SupervisorCallButton';
import { isStandbyRole } from '../../lib/supervisorModel';
import type { SupervisorCallResult, UnifiedSupervisorClient } from '../../lib/unifiedSupervisor';
import { getSupervisorPanel, getSupervisorPrs, listWorktrees, onSupervisorPanelEvent } from '../../lib/tauri';
import { createSupervisorChatClient, desktopChatTransport, type SupervisorChatClient } from '../../lib/supervisorChat';
import { isSupervisorConnectionFailure, useReconnectRetry } from '../../lib/supervisorConnection';
import { useHeldMessageDelivery } from '../../lib/supervisorPaneChat';
import { tr } from '../../mail/app/i18n/language';
import type { PrLane } from '../../lib/supervisorPanel/contract';
import { buildPrLaneView, prChecksByNumber, type WorktreeOnBranch } from '../../lib/supervisorPanel/prLane';
import type { DecisionShelfItem } from '../../remote/chat/DockedDecisionShelf';
import { SupervisorChatSurface, type ChatFeedEntry } from '../supervisorChat/SupervisorChatSurface';
import { Button } from '../ui/button';
import { LogLine } from './ActionLog';
import { BlockerSummary } from './BlockerSummary';
import { HandlingFeedCard, PausedNotice, SessionFeedCard, UnsupervisedNotice } from './ChatFeedCards';
import { SUPERVISOR_COPY, undoneNotice } from './copy';
import { FeedbackLine, OverflowMenu, useLanePause, useSupervisorControls } from './controls';
import { useDesktopSecretRequest } from './DesktopSecretRequest';
import { DesktopSupervisorWorkspace } from './DesktopSupervisorWorkspace';
import { HolderAdopt, holderMenuItems, showsHolderSupervisor } from './HolderAdopt';
import { AdoptableGoalsCard, LeaseNotices, useStandbyLease, type LeaseAdoptResult } from './LeaseStatus';
import { LiveDecision } from './LiveDecision';
import { logLine, PanelSurface } from './PanelSurface';
import { PrSection } from './PrSection';
import { triageControlsFor, triageMenuItems } from './Rows';
import { SupervisorEvent } from './SupervisorEvent';
import { SupervisorReconnecting } from './SupervisorReconnecting';
import { activeRuleCount, SupervisorRulesList } from './SupervisorRulesList';
import { SupervisorSidePanel } from './SupervisorSidePanel';
import { desktopVoicePort } from '../../lib/voiceCallPort';
import { attachLiveVoicePort, desktopLiveVoicePort, type LiveVoicePort } from '../../lib/liveVoiceClient';
import type { VoiceCallPort } from '../../lib/voiceCall';
import { useVoiceConversation } from '../../lib/useVoiceConversation';
import { desktopProjectMemoryActions } from '../../lib/supervisorSetup';
import type { ProjectMemoryActions } from '../../lib/projectMemory';
import { ProjectMemorySwitches } from '../supervisor/ProjectMemorySwitches';
import { CHAT_COPY } from '../../remote/chat/chatCopy';
import { desktopSupervisorSession } from '../../lib/supervisorSession';

export type SupervisorPanelHostProps = {
  onFocusSession: (sessionRef: SessionRef) => void;
  /** Test seams; the defaults talk to the Tauri backend. */
  load?: () => Promise<PanelSnapshot>;
  subscribe?: (handler: (event: PanelEvent) => void) => Promise<() => void>;
  /** Replaces the Tauri-backed writes (tests). `onChanged` is the host's reload. */
  actionsFor?: (input: { openSession: (sessionRef: SessionRef) => void; onChanged: () => void }) => PanelActions;
  /** Session triage and inbox answers (tests); the default is this daemon's agent control. */
  triagePortFor?: (input: { onChanged: () => void }) => SessionTriagePort | null;
  now?: () => number;
  loadTranscript?: TranscriptPageLoader;
  /** The supervisor lease write; the default is the daemon's adopt command. */
  adoptArchived?: (goalIds: readonly string[]) => Promise<SupervisorCallResult>;
  /** Reads the hub snapshot again (a standby's holder view with it); the default is the daemon's. */
  refreshHub?: () => Promise<void>;
  /** The supervisor client the call button drives (goals, hand-overs, lane lifecycle). */
  unifiedClient?: UnifiedSupervisorClient;
  /** The per-project "give my project decisions to agents" switches (setup surface). */
  projectMemory?: ProjectMemoryActions;
  /** The hub's PR lane; the default reads it from this daemon. */
  loadPrs?: () => Promise<PrLane>;
  /** The worktrees a hand-off may use; the default lists the active project's. */
  loadWorktrees?: () => Promise<readonly WorktreeOnBranch[]>;
  /** The project whose worktrees a hand-off may use; absent, no worktree is listed. */
  workspaceId?: string | null;
  /**
   * The workspace the backend registry has accepted. Listing worktrees before
   * registration completes fails with WORKSPACE_NOT_FOUND, so the read waits for
   * this to match `workspaceId` — the same gate the workspace runtime uses.
   */
  registeredWorkspaceId?: string | null;
  /** Supervisor chat (tests); the default goes through this computer's daemon. */
  chatClient?: SupervisorChatClient;
  /** Voice port test seam; defaults to this computer's desktop voice port. */
  voicePort?: VoiceCallPort | null;
  /** Optional currently focused terminal/chat session forwarded to Live Voice V2. */
  activeSession?: { readonly sessionRef: string; readonly title?: string | null } | null;
  /** Whether the supervisor panel is currently shown; defaults to sidebar visibility (true standalone). */
  visible?: boolean;
  /** The hub state of the bot shown; the default follows the bot this daemon hosts. */
  store?: SupervisorStore;
  /** The bot shown, when it is named: `heldBy` is the other machine whose panel is read, `holderId` the machine the bot list says holds it (absent while the list cannot be read in full), `hereId` this computer. */
  bot?: { readonly name: string; readonly heldBy: string | null; readonly holderId?: string; readonly hereId?: string | null };
  /** The bot switcher, drawn beside the title. */
  switcher?: ReactNode;
  /** Desktop dedicated Supervisor rail tab uses the full 2-column workspace layout; sidebar stays compact. */
  layout?: 'sidebar' | 'workspace';
  /** Horizontal macOS traffic-light clearance (px) in the workspace header when sitting beside the rail. */
  trafficLightClearancePx?: number;
};

/** The pause between two reads of the panel that only events of single sessions asked for. */
const SESSION_READ_PAUSE_MS = 2_000;
/** A read that takes longer holds up the next one no more. */
const SESSION_READ_LIMIT_MS = 30_000;

/** `actions` with every write that could not reach the supervisor reported to `onLost`. */
function watchLostWrites(actions: PanelActions, onLost: (error?: unknown) => void): PanelActions {
  const watch = async (call: Promise<PanelActionResult>): Promise<PanelActionResult> => {
    const result = await call;
    if (!result.ok && isSupervisorConnectionFailure(result)) onLost(result);
    return result;
  };
  const { handOffPr } = actions;
  return {
    ...actions,
    answer: (decision, optionIndex) => watch(actions.answer(decision, optionIndex)),
    setPaused: (paused) => watch(actions.setPaused(paused)),
    setLanePaused: (laneKey, paused) => watch(actions.setLanePaused(laneKey, paused)),
    converse: (text, mentions) => watch(actions.converse(text, mentions)),
    stop: (sessionRef) => watch(actions.stop(sessionRef)),
    undo: (actionId) => watch(actions.undo(actionId)),
    turnOn: () => watch(actions.turnOn()),
    ...(handOffPr ? { handOffPr: (target: HandOffTarget) => watch(handOffPr(target)) } : {}),
  };
}

/**
 * The same for the supervisor client the call button drives: its goal, hand-over and lane
 * lifecycle requests (and memory writes) go to the holder too, and one that could not reach it
 * makes the panel reconnect like any other write.
 */
export function watchClientLostWrites(client: UnifiedSupervisorClient, onLost: (error?: unknown) => void): UnifiedSupervisorClient {
  const watch = async (call: Promise<SupervisorCallResult>): Promise<SupervisorCallResult> => {
    const result = await call;
    if (result.kind === 'error' && isSupervisorConnectionFailure(result)) onLost(result);
    return result;
  };
  return {
    ...client,
    request: (envelope) => watch(client.request(envelope)),
    remember: (envelope) => watch(client.remember(envelope)),
  };
}

async function adoptResult(call: Promise<SupervisorCallResult>): Promise<LeaseAdoptResult> {
  const result = await call;
  return result.kind === 'ok' ? { kind: 'ok' } : { kind: 'error', message: result.message, ...(result.code ? { code: result.code } : {}) };
}

function isDesktopTauriRuntime(): boolean {
  if (typeof window === 'undefined' || !('__TAURI_INTERNALS__' in window)) return false;
  const nav = typeof navigator !== 'undefined' ? navigator : null;
  const ua = nav?.userAgent ?? '';
  const platform = nav?.platform ?? '';
  return !(/iPhone|iPad|iPod|Android/i.test(ua) || /iPhone|iPad|iPod|Android/i.test(platform));
}

/**
 * The left sidebar's Supervisor: loads the panel snapshot, folds in panel.* events through the
 * shared reducer and composes the shared PanelSurface. While the supervisor does not answer, or
 * moves, it shows a reconnecting spinner beside the last view and reads again by itself.
 */
export function SupervisorPanelHost({
  onFocusSession,
  load = getSupervisorPanel,
  subscribe = onSupervisorPanelEvent,
  actionsFor = desktopPanelActions,
  triagePortFor = desktopSessionTriagePort,
  now = Date.now,
  loadTranscript = loadDesktopTranscriptPage,
  store = desktopSupervisorStore,
  bot,
  switcher,
  adoptArchived = store.adoptArchivedGoals,
  refreshHub = store.refresh,
  unifiedClient: unifiedClientProp = store.unifiedClient,
  projectMemory = desktopProjectMemoryActions,
  loadPrs = getSupervisorPrs,
  loadWorktrees,
  workspaceId = null,
  registeredWorkspaceId,
  visible,
  layout = 'sidebar',
  trafficLightClearancePx = 0,
  chatClient,
  voicePort: voicePortProp,
  activeSession = null,
}: SupervisorPanelHostProps) {
  const sidebarVisible = useContext(SidebarSupervisorVisibilityContext);
  const isVisible = visible ?? sidebarVisible;
  const [snapshot, setSnapshot] = useState<PanelSnapshot | null>(null);
  const [prLane, setPrLane] = useState<PrLane | null>(null);
  const [worktrees, setWorktrees] = useState<readonly WorktreeOnBranch[]>([]);
  const [tick, setTick] = useState(() => now());
  // Supervisor chat goes through this computer's daemon (`cmd_supervisor_chat`).
  const chat = useMemo(() => ({ client: chatClient ?? createSupervisorChatClient(desktopChatTransport()) }), [chatClient]);
  // When the panel last heard from the supervisor, and whether the last read failed.
  const [heardAtMs, setHeardAtMs] = useState<number | null>(null);
  // The last read got no answer, or a write could not reach the supervisor: read again until it does.
  const [lost, setLost] = useState(false);
  const [lastError, setLastError] = useState<unknown>(null);
  // The lease (role and holder) the panel in `snapshot` was read under; null until a read lands.
  // A view read under another holder is never shown as the current one's.
  const [readKey, setReadKey] = useState<string | null>(null);
  const leaseKeyNowRef = useRef<string | null>(null);
  const nowRef = useRef(now);
  nowRef.current = now;
  const loadRef = useRef(load);
  loadRef.current = load;
  const reloadSeq = useRef(0);
  // What a `panel.resync` does (read the hub and the panel again); set once both exist below.
  const resyncRef = useRef<(event: { sessionRef?: string | null }) => void>(() => undefined);

  useEffect(() => {
    let disposed = false;
    let loaded = false;
    const early: PanelEvent[] = [];
    let unlisten: (() => void) | undefined;

    // Subscribe before the first load so an event racing it is replayed, not lost.
    void subscribe((event) => {
      if (disposed) return;
      // The PR lane is not part of the snapshot: its own frame replaces it whole.
      if (event.type === 'panel.prs') {
        setPrLane(event.lane);
        return;
      }
      // The source says what is on screen may be stale (on a standby: the holder came back, or
      // stopped answering), so both reads are made again; nothing in the snapshot changes here.
      if (event.type === 'panel.resync') {
        resyncRef.current(event);
        return;
      }
      if (!loaded) early.push(event);
      else {
        setSnapshot((current) => (current ? applyPanelEvent(current, event) : current));
        setHeardAtMs(nowRef.current());
      }
    })
      .then((dispose) => {
        if (disposed) dispose();
        else unlisten = dispose;
      })
      .catch(() => undefined);

    // The first read races a lease move like any other read: when a newer read started, or the
    // lease changed while it was in flight, its answer is not this holder's view and is dropped.
    const seq = (reloadSeq.current += 1);
    const startedUnder = leaseKeyNowRef.current;
    const isStale = () => reloadSeq.current !== seq || leaseKeyNowRef.current !== startedUnder;
    load().then(
      (initial) => {
        if (disposed) return;
        loaded = true;
        const pending = early.splice(0);
        if (isStale()) {
          setSnapshot((current) => (current ? pending.reduce(applyPanelEvent, current) : current));
          return;
        }
        setLost(false);
        setLastError(null);
        setReadKey(leaseKeyNowRef.current);
        setHeardAtMs(nowRef.current());
        setSnapshot(pending.reduce(applyPanelEvent, initial));
      },
      (err) => {
        if (disposed) return;
        // What arrived meanwhile is in the next read, which the retry below makes.
        loaded = true;
        early.length = 0;
        if (!isStale()) {
          setLastError(err);
          setLost(true);
        }
      },
    );

    return () => {
      disposed = true;
      unlisten?.();
    };
  }, [load, subscribe]);

  // Ages ("waiting 23 min") move without an event; one slow tick keeps them honest while visible.
  useEffect(() => {
    if (!isVisible) return;
    setTick(now());
    const timer = window.setInterval(() => setTick(now()), 30_000);
    return () => window.clearInterval(timer);
  }, [isVisible, now]);

  // The PR lane is its own read and its own frame (`panel.prs`); a build without the route keeps
  // the section hidden instead of showing an empty lane that claims nothing waits on the owner.
  const loadPrsRef = useRef(loadPrs);
  loadPrsRef.current = loadPrs;
  const refreshPrs = useCallback(() => {
    loadPrsRef.current().then(
      (lane) => setPrLane(lane),
      () => setPrLane(null),
    );
  }, []);
  useEffect(() => {
    refreshPrs();
  }, [refreshPrs]);

  // A hand-off needs the checkout on the PR's head branch; it is read when the lane arrives and
  // after a hand-off, never created here. Deferred while hidden and refreshed once on reveal if dirty.
  const loadWorktreesRef = useRef(loadWorktrees);
  loadWorktreesRef.current = loadWorktrees;
  const worktreesDirtyRef = useRef(true);
  const lastWorktreesInputsRef = useRef<{
    prLane: PrLane | null;
    registeredWorkspaceId: string | null | undefined;
    workspaceId: string | null;
  } | null>(null);
  useEffect(() => {
    const prev = lastWorktreesInputsRef.current;
    if (
      prev === null ||
      prev.prLane !== prLane ||
      prev.registeredWorkspaceId !== registeredWorkspaceId ||
      prev.workspaceId !== workspaceId
    ) {
      lastWorktreesInputsRef.current = { prLane, registeredWorkspaceId, workspaceId };
      worktreesDirtyRef.current = true;
    }
    if (!isVisible || !worktreesDirtyRef.current) return;
    // A host whose registration was rejected cannot list worktrees: the read
    // would fail with WORKSPACE_NOT_FOUND and (with no host at all) look like a
    // local listing. Wait until registration accepts this workspace.
    if (registeredWorkspaceId !== undefined && registeredWorkspaceId !== workspaceId) return;
    const read = loadWorktreesRef.current ?? (workspaceId ? () => listWorktrees(workspaceId) : null);
    if (!read) return;
    let disposed = false;
    read().then(
      (list) => {
        if (!disposed) {
          worktreesDirtyRef.current = false;
          setWorktrees(list);
        }
      },
      () => undefined,
    );
    return () => {
      disposed = true;
    };
  }, [isVisible, prLane, registeredWorkspaceId, workspaceId]);

  // After an accepted write the hub is read again; only the newest read lands, and a failed
  // read keeps what is on screen.
  const reload = useCallback(() => {
    const seq = (reloadSeq.current += 1);
    const read = loadRef.current().then(
      (next) => {
        if (reloadSeq.current !== seq) return;
        setSnapshot(next);
        setLost(false);
        setLastError(null);
        setReadKey(leaseKeyNowRef.current);
        setHeardAtMs(nowRef.current());
      },
      (err) => {
        if (reloadSeq.current === seq) {
          setLastError(err);
          setLost(true);
        }
      },
    );
    refreshPrs();
    return read;
  }, [refreshPrs]);


  // A write that could not reach the supervisor reads the hub and the panel again, the same as a
  // read that got no answer.
  const refreshHubRef = useRef(refreshHub);
  refreshHubRef.current = refreshHub;
  // A busy machine changes sessions all the time: the next read for one waits until the last has
  // ended and this long after it, and answers every event since.
  const sessionReadRef = useRef({ isWaiting: false, isDue: false });
  const isMountedRef = useRef(true);
  useEffect(() => {
    isMountedRef.current = true;
    return () => { isMountedRef.current = false; };
  }, []);
  const readForSession = () => {
    const pending = sessionReadRef.current;
    pending.isDue = pending.isWaiting;
    if (pending.isWaiting) return;
    pending.isWaiting = true;
    const read = withTimeout(reload(), SESSION_READ_LIMIT_MS, "supervisor panel read").catch((error) => {
      console.warn("The supervisor panel was not read:", error);
      pending.isDue = true;
    });
    void read.then(() => setTimeout(() => {
      pending.isWaiting = false;
      if (pending.isDue && isMountedRef.current) readForSession();
    }, SESSION_READ_PAUSE_MS));
  };
  // A resync naming one session says only that row is stale: the lease and the holder view did
  // not change, so only the panel is read again.
  resyncRef.current = (event) => {
    if (event.sessionRef) return readForSession();
    void refreshHubRef.current();
    void reload();
  };
  const onLost = useCallback((err?: unknown) => {
    if (err !== undefined) setLastError(err);
    setLost(true);
  }, []);
  const actions = useMemo(
    () => watchLostWrites(actionsFor({ openSession: onFocusSession, onChanged: () => void reload() }), onLost),
    [actionsFor, onFocusSession, reload, onLost],
  );
  const unifiedClient = useMemo(
    () => watchClientLostWrites(unifiedClientProp, onLost),
    [unifiedClientProp, onLost],
  );
  const triagePort = useMemo(() => triagePortFor({ onChanged: () => void reload() }), [triagePortFor, reload]);
  const triage = useSessionTriage(triagePort, snapshot?.sessions);
  const { apply: applyTriage } = triage;
  const activeSessionRefCurrent = useRef(activeSession?.sessionRef ?? null);
  activeSessionRefCurrent.current = activeSession?.sessionRef ?? null;
  const activeSessionTitleCurrent = useRef(activeSession?.title ?? null);
  activeSessionTitleCurrent.current = activeSession?.title ?? null;
  const [defaultVoicePort] = useState<VoiceCallPort | null>(() => {
    if (voicePortProp !== undefined) return null;
    const port = desktopVoicePort();
    if (!isDesktopTauriRuntime()) return port;
    const live = desktopLiveVoicePort();
    const contextualLive: LiveVoicePort = {
      ...live,
      startSession: (request = {}) =>
        live.startSession({
          ...(activeSessionRefCurrent.current ? { activeSessionRef: activeSessionRefCurrent.current } : {}),
          ...(activeSessionTitleCurrent.current ? { activeSessionTitle: activeSessionTitleCurrent.current } : {}),
          ...request,
        }),
    };
    return attachLiveVoicePort(port, contextualLive);
  });
  const resolvedVoicePort = voicePortProp === undefined ? defaultVoicePort : voicePortProp;

  // Legacy lanes are a property of their session: the hub snapshot is read only to find which
  // sessions carry a goal and whether it is paused.
  const { snapshot: hub } = useSupervisor(store);
  const holderMachineId = hub.hub.holderMachineId ?? null;
  // A supervisor of this computer is drawn once its hub answered or failed to: the chat picks its
  // thread when it is drawn, by who serves the bot. A bot held elsewhere has no hub here.
  const awaitingFirst = useSyncExternalStore(store.subscribe, store.awaitingFirst, store.awaitingFirst);
  const hubPending = awaitingFirst && !bot?.heldBy;

  // A view is the holder's that served it: when the lease moves (or this computer takes it) the
  // previous holder's panel and read time are dropped and the panel is read again.
  const leaseKey = `${hub.hub.role ?? ''}:${holderMachineId ?? ''}`;
  leaseKeyNowRef.current = leaseKey;
  const fromRead = readKey === leaseKey;
  const leaseKeyRef = useRef(leaseKey);
  useEffect(() => {
    if (leaseKeyRef.current === leaseKey) return;
    leaseKeyRef.current = leaseKey;
    setHeardAtMs(null);
    void reload();
  }, [leaseKey, reload]);

  useEffect(() => {
    if (fromRead && snapshot && holderMachineId && isStandbyRole(hub.hub.role)) store.rememberPanelSnapshot(holderMachineId, snapshot);
  }, [store, fromRead, snapshot, holderMachineId, hub.hub.role]);
  // The call reads the supervisor through the daemon the same way the panel does; before the
  // first unified view arrives there is nothing to talk to, so no button is offered.
  const lastUnified = store.getLastUnified();
  const goals = useMemo(
    () => legacyGoalsBySession(snapshot?.sessions.map((session) => session.sessionRef) ?? [], hub.lanes),
    [snapshot, hub.lanes],
  );

  // The stored conversation is read again whenever the panel or the hub snapshot changed while
  // visible; updates while hidden mark dirty and trigger one refresh when revealed.
  const transcriptVersionRef = useRef<{ snapshot: PanelSnapshot | null; hub: typeof hub } | null>(null);
  const lastTranscriptInputsRef = useRef<{ snapshot: PanelSnapshot | null; hub: typeof hub } | null>(null);
  const transcriptDirtyRef = useRef(true);
  if (
    lastTranscriptInputsRef.current === null ||
    lastTranscriptInputsRef.current.snapshot !== snapshot ||
    lastTranscriptInputsRef.current.hub !== hub
  ) {
    lastTranscriptInputsRef.current = { snapshot, hub };
    transcriptDirtyRef.current = true;
  }
  if (isVisible && (transcriptVersionRef.current === null || transcriptDirtyRef.current)) {
    transcriptVersionRef.current = { snapshot, hub };
    transcriptDirtyRef.current = false;
  }
  const transcript = useTranscript(
    isVisible || transcriptVersionRef.current !== null ? loadTranscript : null,
    transcriptVersionRef.current,
  );

  // A standby paired to the holder shows the holder's supervisor. When the holder could not be
  // read (the hub's holder view or this panel's own read says so) the last view read stays on
  // screen read-only. A routine events reconnect is neither, so it never shows the spinner.
  const holderShown = showsHolderSupervisor(hub.hub);
  // A bot read on the machine that holds it: nothing is queued here for it, and what only this
  // computer's hub offers is not shown. It has no holder view here, so its own unanswered read is
  // what says the holder is out of reach.
  const awayBot = bot?.heldBy ? bot.name : null;
  const standbyCard = isStandbyRole(hub.hub.role) && !holderShown;
  const reconnecting = standbyCard || lost || (holderShown && Boolean(hub.hub.holderView?.error));
  const unpairedError =
    isStandbyRole(hub.hub.role) && hub.hub.holderPairing && hub.hub.holderPairing !== 'paired'
      ? {
          code: 'SUPERVISOR_HOLDER_REPAIR_REQUIRED',
          ...(bot?.heldBy ? { details: { hostLabel: bot.heldBy } } : {}),
        }
      : undefined;
  const reconnectingError = unpairedError ?? (holderShown ? hub.hub.holderView?.error : undefined) ?? lastError;
  // Writes for another machine's supervisor wait until it answers again.
  const readOnly = reconnecting && (holderShown || awayBot !== null);
  useReconnectRetry(reconnecting && isVisible, () => Promise.all([refreshHub(), reload()]));
  // The base view (the holder's last one read while this panel has none of its own, else this
  // panel's read), with the owner's pending triage marks painted on.
  // Before anything was read from another machine's bot, the empty view would offer to turn it on.
  const unread = hubPending || (awayBot !== null && readKey === null);
  const baseSnapshot = unread ? null : holderShown && !fromRead ? store.getLastPanelSnapshot(holderMachineId) : snapshot;
  const shownSnapshot = useMemo(() => (baseSnapshot ? applyTriage(baseSnapshot) : null), [baseSnapshot, applyTriage]);
  const adopt = (goalIds: readonly string[]) => adoptResult(adoptArchived(goalIds));
  const lease = useStandbyLease(adopt);
  // Messages the supervisor chat holds here are offered to the holder again even while no chat is open.
  useHeldMessageDelivery(chat.client);
  const here = bot?.heldBy ?? 'This computer';
  const adoptRow = holderShown ? <HolderAdopt lease={lease} adoptable={hub.hub.adoptable ?? []} /> : null;
  // The voice call runs on this computer's hub, so a bot held elsewhere has none.
  const call = awayBot
    ? null
    : lastUnified && !readOnly
      ? { view: lastUnified, client: unifiedClient, projectId: lastUnified.projects[0]?.projectId ?? null }
      : undefined;
  const sidebarChatClient = chatClient ?? (typeof isTauri === 'function' && isTauri() ? chat.client : null);
  const sidebarUsesChat =
    layout === 'sidebar' && Boolean(sidebarChatClient) && !standbyCard && Boolean(shownSnapshot && !shownSnapshot.setupRequired);
  const usesChatVoice = layout === 'workspace' || sidebarUsesChat;
  // Legacy actions.converse voice is only used when the fallback PanelSurface is mounted; chat surfaces
  // send what they hear through the pane chat.
  const voiceConversation = useVoiceConversation({
    port: usesChatVoice || awayBot ? null : resolvedVoicePort,
    send: (text) =>
      actions.converse(text, []).then((result) => (result.ok && result.reply ? result.reply.text : "")),
  });
  const contextualVoiceConversation = useMemo(
    () =>
      voiceConversation
        ? {
            ...voiceConversation,
            activeSessionRef: activeSession?.sessionRef ?? null,
            activeSessionTitle: activeSession?.title ?? null,
          }
        : undefined,
    [activeSession?.sessionRef, activeSession?.title, voiceConversation],
  );
  const sidebarView = useMemo(
    () => (shownSnapshot ? buildPanelView(shownSnapshot, { nowMs: tick }) : null),
    [shownSnapshot, tick],
  );
  const [sidebarDetailsOpen, setSidebarDetailsOpen] = useState(false);
  const sidebarMoodId = chat.client.botId ?? DEFAULT_BOT_ID;
  useEffect(() => {
    setSupervisorDecisions(sidebarMoodId, sidebarView?.decisions.length ?? 0, sidebarView?.handling.length ?? 0);
  }, [sidebarMoodId, sidebarView?.decisions.length, sidebarView?.handling.length]);
  const sidebarPrView = useMemo(
    () => (prLane ? buildPrLaneView(prLane, worktrees) : null),
    [prLane, worktrees],
  );
  const sidebarPrChecks = useMemo(() => (prLane ? prChecksByNumber(prLane) : undefined), [prLane]);
  const sidebarControls = useSupervisorControls(actions, sidebarView?.paused ?? false);
  const sidebarLanes = useLanePause(actions, sidebarControls.feedback);
  const sidebarSecretRequestFor = useDesktopSecretRequest(shownSnapshot, triagePort);
  if (layout === 'workspace') {
    const standby = standbyCard ? <AdoptableGoalsCard hub={hub.hub} here={here} adoptArchived={adopt} /> : undefined;
    return (
      <DesktopSupervisorWorkspace
        snapshot={shownSnapshot}
        actions={actions}
        triage={triage}
        secretPort={triagePort}
        nowMs={tick}
        computerLabel={bot?.heldBy ?? 'this computer'}
        standby={standby}
        lease={<LeaseNotices hub={hub.hub} here={here} />}
        switcher={switcher}
        automations={!awayBot}
        prLane={prLane}
        worktrees={worktrees}
        projectMemory={projectMemory}
        call={call}
        // A standby's own list describes this binary, not the holder's that would connect.
        messengers={hub.hub.role === 'standby' ? undefined : hub.hub.messengers}
        transcript={transcript}
        voicePort={awayBot ? null : resolvedVoicePort}
        activeSession={activeSession}
        connection={{ updatedAtMs: heardAtMs, reconnecting, error: reconnectingError }}
        trafficLightClearancePx={trafficLightClearancePx}
        holder={holderShown ? <HolderAdopt lease={lease} adoptable={[]} /> : null}
        menuItems={holderShown ? holderMenuItems(hub.hub, lease) : undefined}
        readOnly={readOnly}
        visible={isVisible}
        chat={chat}
      />
    );
  }

  if (sidebarUsesChat && sidebarChatClient && shownSnapshot && sidebarView) {
    const { feedback: sidebarFeedback } = sidebarControls;
    const sessionByRef = new Map(shownSnapshot.sessions.map((session) => [session.sessionRef, session] as const));
    const decisionItems: DecisionShelfItem[] = sidebarView.decisions.map((decision) => ({
      id: `decision:${decision.promptId}`,
      label: decision.sessionTitle
        ? `${decision.sessionTitle}${decision.hostLabel ? ` · ${decision.hostLabel}` : ''}`
        : CHAT_COPY.needsYourAnswer,
      tone: decision.blocking ? 'danger' : 'warning',
      kind: decision.origin === 'inboxAsk' || decision.origin === 'inboxSecret' ? 'question' : 'approval',
      content: (
        <fieldset disabled={readOnly} className="m-0 min-w-0 border-0 p-0">
          <LiveDecision
            decision={decision}
            actions={actions}
            showShortcuts
            renderSecretRequest={sidebarSecretRequestFor(decision)}
          />
        </fieldset>
      ),
    }));
    // Beside what waits: a held draft and a goal have no other place in the sidebar to act on them.
    const listedRows = sidebarView.sessions.filter((row) => row.waiting || row.heldDraft || goals.has(row.sessionRef));
    const undo = (id: number) => {
      const entry = sidebarView.log.all.find((line) => line.id === id);
      void sidebarFeedback.report(actions.undo(id), entry ? undoneNotice(entry.summary) : undefined);
    };
    const sidebarFeed: ChatFeedEntry[] = [
      ...listedRows.map((row) => {
        const session = sessionByRef.get(row.sessionRef);
        const goal = goals.get(row.sessionRef);
        const atMs = session?.stateSinceMs ?? tick;
        const draftRequestId = row.heldDraft?.draftRequestId;
        const label = row.waiting ? (row.glyph === 'failed' ? 'stopped' : 'waiting') : row.heldDraft ? 'holding a draft' : 'goal';
        return {
          key: 'session:' + row.sessionRef,
          atMs,
          open: true,
          node: (
            <SupervisorEvent label={label} tone={row.waiting ? 'warning' : undefined} atMs={atMs} disabled={readOnly}>
              <SessionFeedCard
                row={row}
                goal={goal}
                snoozedLabel={session ? sessionTriageChips(session, tick).snoozedLabel : null}
                heldDraft={
                  row.heldDraft
                    ? {
                        unknown: row.heldDraft.unknown,
                        onClear: draftRequestId ? () => void triage.clearUnknownDraft(row.sessionRef, draftRequestId) : undefined,
                      }
                    : null
                }
                menuItems={[
                  ...(session ? triageMenuItems(triageControlsFor(triage, session)) : []),
                  ...(goal
                    ? [
                        {
                          label: goal.paused ? SUPERVISOR_COPY.resume : SUPERVISOR_COPY.pause,
                          disabled: sidebarLanes.pausingLanes.has(goal.laneKey),
                          onSelect: () => void sidebarLanes.toggleLane(goal),
                        },
                      ]
                    : []),
                ]}
                onOpen={() => actions.openSession(row.sessionRef)}
              />
            </SupervisorEvent>
          ),
        };
      }),
      ...sidebarView.handling.map((entry) => {
        const ref = entry.sessionRef;
        const session = ref ? shownSnapshot.sessions.find((s) => s.sessionRef === ref) : undefined;
        return {
          key: 'handling:' + entry.id,
          atMs: entry.createdAtMs,
          open: true,
          node: (
            <SupervisorEvent label="working on it" atMs={entry.createdAtMs} disabled={readOnly}>
              <HandlingFeedCard
                entry={entry}
                title={session?.title}
                onStop={ref ? () => actions.stop(ref) : undefined}
                feedback={sidebarFeedback}
              />
            </SupervisorEvent>
          ),
        };
      }),
      ...sidebarView.log.all.map((entry) => ({
        key: 'log:' + entry.id,
        atMs: entry.createdAtMs,
        node: (
          <SupervisorEvent compact disabled={readOnly}>
            <ol className="flex flex-col">
              <LogLine line={logLine(entry, tick)} onUndo={undo} />
            </ol>
          </SupervisorEvent>
        ),
      })),
    ];
    const sidebarBanner = (
      <>
        <LeaseNotices hub={hub.hub} here={here} />
        {adoptRow}
        <FeedbackLine feedback={sidebarFeedback} />
        {sidebarView.paused ? (
          <PausedNotice disabled={sidebarControls.pausing || readOnly} onResume={() => void sidebarControls.togglePause()} />
        ) : null}
        {sidebarView.unsupervisedHosts ? <UnsupervisedNotice text={sidebarView.unsupervisedHosts} /> : null}
        <BlockerSummary blockers={sidebarView.blockers.filter((line) => line.kind === 'stalled')} onOpen={(ref) => actions.openSession(ref)} />
      </>
    );
    const sidebarHeaderActions = (
      <>
        {call !== null ? (
          <SupervisorCallButton
            variant="icon"
            disabled={!call}
            view={call?.view ?? null}
            client={call?.client ?? null}
            projectId={call?.projectId ?? null}
            activeSessionRef={activeSession?.sessionRef ?? null}
            activeSessionTitle={activeSession?.title ?? null}
          />
        ) : null}
        <Button
          type="button"
          size="sm"
          variant="ghost"
          data-testid="supervisor-details-toggle"
          aria-label={tr("Supervisor details", "수퍼바이저 세부 정보")}
          aria-expanded={sidebarDetailsOpen}
          title={tr("Activity, memory and harnesses", "활동, 메모리, 하네스")}
          onClick={() => setSidebarDetailsOpen((open) => !open)}
          className={cn(
            'h-7 w-7 p-0 text-chat-foreground-secondary hover:bg-chat-row-hover hover:text-chat-foreground',
            sidebarDetailsOpen && 'bg-chat-row-hover text-chat-foreground',
          )}
        >
          <PanelRight aria-hidden className="size-4" />
        </Button>
        <OverflowMenu
          label={tr("More supervisor actions", "수퍼바이저 메뉴")}
          trigger={<Ellipsis aria-hidden className="size-4" />}
          items={[
            {
              label: sidebarView.paused ? SUPERVISOR_COPY.resume : SUPERVISOR_COPY.pause,
              icon: sidebarView.paused ? <Play aria-hidden className="size-3.5" /> : <Pause aria-hidden className="size-3.5" />,
              disabled: sidebarControls.pausing || readOnly,
              onSelect: () => void sidebarControls.togglePause(),
            },
            ...(holderShown ? holderMenuItems(hub.hub, lease) : []),
          ]}
        />
      </>
    );
    const sidebarRulesOnCount = activeRuleCount(shownSnapshot.rules);
    return (
      <div
        data-testid="supervisor-panel"
        data-layout="chat"
        className="flex min-h-0 flex-1 flex-col overflow-hidden text-xs"
      >
        {switcher ? <div className="flex min-w-0 shrink-0 justify-end px-3 pb-1 pt-1">{switcher}</div> : null}
        <SupervisorChatSurface
          client={sidebarChatClient}
          variant="desktop"
          compact
          headerActions={sidebarHeaderActions}
          banner={sidebarBanner}
          feed={sidebarFeed}
          decisionItems={decisionItems}
          onOpenSession={awayBot ? undefined : onFocusSession}
          supervisorSession={awayBot ? undefined : (verb) => desktopSupervisorSession(verb, sidebarChatClient.botId)}
          voicePort={awayBot || readOnly ? null : resolvedVoicePort}
          activeSessionRef={activeSession?.sessionRef ?? null}
          activeSessionTitle={activeSession?.title ?? null}
          active={isVisible}
          readOnly={false}
          reconnecting={reconnecting}
          reconnectingError={reconnectingError}
          className="min-h-0 flex-1"
        />
        <SupervisorSidePanel
          open={sidebarDetailsOpen}
          onOpenChange={setSidebarDetailsOpen}
          forceSheet
          client={sidebarChatClient}
          readOnly={readOnly}
          computerLabel={here}
          activityContent={
            <>
              {sidebarPrView ? <PrSection view={sidebarPrView} actions={actions} checks={sidebarPrChecks} status={prLane?.status} /> : null}
              <section aria-label={SUPERVISOR_COPY.rules} className="flex flex-col gap-2">
                <div className="flex items-center justify-between px-0.5 text-xs font-medium uppercase tracking-wide text-muted-foreground">
                  <span>{SUPERVISOR_COPY.rules}</span>
                  <span className="tabular-nums">{sidebarRulesOnCount} on</span>
                </div>
                <SupervisorRulesList rules={shownSnapshot.rules} onChangeRule={(instruction) => actions.converse(instruction, [])} />
              </section>
              {projectMemory ? <ProjectMemorySwitches actions={projectMemory} /> : null}
            </>
          }
        />
      </div>
    );
  }

  return (
    <div
      data-testid="supervisor-panel"
      className="min-h-0 flex-1 overflow-y-auto px-3 pb-3 pt-1 text-xs scrollbar-sleek"
    >
      {switcher ? <div className="flex min-w-0 justify-end pb-1">{switcher}</div> : null}
      {standbyCard ? (
        // Another computer holds the account supervisor lease and this one cannot show it yet: it
        // never offers to turn a second supervisor on.
        <div className="flex min-h-full flex-col gap-3">
          <SupervisorReconnecting fill error={reconnectingError} />
          <AdoptableGoalsCard hub={hub.hub} here={here} adoptArchived={adopt} />
        </div>
      ) : shownSnapshot ? (
        <div className="flex flex-col gap-3">
          {reconnecting ? <SupervisorReconnecting error={reconnectingError} /> : null}
          <LeaseNotices hub={hub.hub} here={here} />
          {adoptRow}
          {call ? (
            <div data-testid="supervisor-call" className="flex min-h-9 items-center gap-2">
              <span className="text-muted-foreground">{tr("Talk to the supervisor", "수퍼바이저와 대화")}</span>
              <SupervisorCallButton
                view={call.view}
                client={call.client}
                projectId={call.projectId}
                activeSessionRef={activeSession?.sessionRef ?? null}
                activeSessionTitle={activeSession?.title ?? null}
              />
            </div>
          ) : null}
          {/* A read-only view disables every control of the panel at once. */}
          <PanelSurface snapshot={shownSnapshot} actions={actions} nowMs={tick} goals={goals} computerLabel={bot?.heldBy ?? 'this computer'} transcript={transcript} voiceConversation={awayBot ? undefined : contextualVoiceConversation} prLane={prLane} worktrees={worktrees} triage={triage} secretPort={triagePort} readOnly={readOnly} />
          <fieldset disabled={readOnly} className="m-0 min-w-0 border-0 p-0">
            <ProjectMemorySwitches actions={projectMemory} />
          </fieldset>
        </div>
      ) : reconnecting ? (
        <div className="flex min-h-full flex-col">
          <SupervisorReconnecting fill error={reconnectingError} />
        </div>
      ) : (
        <p className="text-muted-foreground">{tr("Loading supervisor…", "수퍼바이저 불러오는 중…")}</p>
      )}
    </div>
  );
}
