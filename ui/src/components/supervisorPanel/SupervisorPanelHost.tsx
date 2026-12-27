import { isTauri } from '@tauri-apps/api/core';
import { Ellipsis, PanelRight, Pause, Play } from 'lucide-react';
import { useCallback, useContext, useEffect, useMemo, useRef, useState, useSyncExternalStore, type ReactNode } from 'react';
import { SidebarSupervisorVisibilityContext } from '../sidebar/SidebarView';
import { cn } from '../../lib/cn';
import { DEFAULT_BOT_ID } from '../../lib/supervisorBots';
import { setSupervisorDecisions } from '../../lib/supervisorMoodStore';

import type { HandOffTarget, PanelActionResult, PanelActions } from '../../lib/supervisorPanel/actions';
import type { PanelEvent, PanelSnapshot, SessionRef } from '../../lib/supervisorPanel/contract';
import { desktopPanelActions } from '../../lib/supervisorPanel/desktopActions';
import { desktopSessionTriagePort } from '../../lib/supervisorPanel/desktopTriagePort';
import { useSessionTriage, type SessionTriagePort } from '../../lib/supervisorPanel/usePanelAttention';
import { emptyPanelSnapshot } from '../../lib/supervisorPanel/emptySnapshot';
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
import type { PrLane } from '../../lib/supervisorPanel/contract';
import { buildPrLaneView, prChecksByNumber, type WorktreeOnBranch } from '../../lib/supervisorPanel/prLane';
import type { DecisionShelfItem } from '../../remote/chat/DockedDecisionShelf';
import { chatView, isUnlistedBot, useServing } from '../supervisorChat/composerKeep';
import { SupervisorChatSurface, type ChatFeedEntry } from '../supervisorChat/SupervisorChatSurface';
import { Button } from '../ui/button';
import { LogLine } from './ActionLog';
import { BlockerSummary } from './BlockerSummary';
import { HandlingFeedCard, PausedNotice, SessionFeedCard, UnsupervisedNotice } from './ChatFeedCards';
import { SUPERVISOR_COPY, undoneNotice } from './copy';
import { FeedbackLine, OverflowMenu, useLanePause, useSupervisorControls } from './controls';
import { useDesktopSecretRequest } from './DesktopSecretRequest';
import { DesktopSupervisorWorkspace } from './DesktopSupervisorWorkspace';
import { awayBotText, HolderBanner, holderFailureOf, holderFailureText, holderMenuItems, holderName, showsHolderSupervisor, type HolderFailure } from './HolderBanner';
import { LeaseNotices, StandbyCard, useStandbyLease, type LeaseAdoptResult } from './LeaseStatus';
import { LiveDecision } from './LiveDecision';
import { logLine, PanelSurface } from './PanelSurface';
import { PrSection } from './PrSection';
import { triageControlsFor, triageMenuItems } from './Rows';
import { SupervisorEvent } from './SupervisorEvent';
import { activeRuleCount, SupervisorRulesList } from './SupervisorRulesList';
import { SupervisorSidePanel } from './SupervisorSidePanel';
import { desktopVoicePort } from '../../lib/voiceCallPort';
import type { VoiceCallPort } from '../../lib/voiceCall';
import { useVoiceConversation } from '../../lib/useVoiceConversation';
import { desktopProjectMemoryActions } from '../../lib/supervisorSetup';
import type { ProjectMemoryActions } from '../../lib/projectMemory';
import { ProjectMemorySwitches } from '../supervisor/ProjectMemorySwitches';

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

const READ_ERROR = "Couldn't read the supervisor.";
const SIDEBAR_CHAT_HOLDER_AWAY =
  "The supervisor's computer is unreachable, so new threads can't start. Messages in open threads are queued and delivered when it returns.";

/** What the bot list says serves a bot this computer hosts; null when it does not say. */
function listedServing(bot: SupervisorPanelHostProps['bot']): string | null {
  if (!bot?.holderId || !bot.hereId) return null;
  return bot.holderId === bot.hereId ? 'here' : bot.holderId;
}

/** `actions` with every refused write that names an out-of-reach holder reported to `onFailure`. */
function watchHolderFailures(actions: PanelActions, onFailure: (failure: HolderFailure) => void): PanelActions {
  const watch = async (call: Promise<PanelActionResult>): Promise<PanelActionResult> => {
    const result = await call;
    const failure = result.ok ? null : holderFailureOf(result);
    if (failure) onFailure(failure);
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
 * lifecycle requests (and memory writes) go to the holder too, and a refusal for being out of
 * reach turns the view read-only like any other write.
 */
export function watchClientHolderFailures(
  client: UnifiedSupervisorClient,
  onFailure: (failure: HolderFailure) => void,
): UnifiedSupervisorClient {
  const watch = async (call: Promise<SupervisorCallResult>): Promise<SupervisorCallResult> => {
    const result = await call;
    const failure = result.kind === 'error' ? holderFailureOf(result) : null;
    if (failure) onFailure(failure);
    return result;
  };
  return {
    ...client,
    request: (envelope) => watch(client.request(envelope)),
    remember: (envelope) => watch(client.remember(envelope)),
  };
}

/**
 * Sends queued in this machine's chat outbox while `enabled` (the holder is out of reach): read
 * once, then again whenever an `outboxChanged` event says an outbox changed. Null while unknown.
 */
function useQueuedOutboxCount(client: SupervisorChatClient, enabled: boolean): number | null {
  const [count, setCount] = useState<number | null>(null);
  useEffect(() => {
    if (!enabled) {
      setCount(null);
      return;
    }
    let disposed = false;
    const read = () =>
      void client.outboxList().then((result) => {
        if (!disposed && result.ok) setCount(result.value.entries.filter((entry) => entry.state === 'queued').length);
      });
    read();
    // The event may name another machine's outbox (a holder's frames are relayed here), so the
    // count always comes from this machine's own list.
    const stop = client.subscribe((event) => {
      if (event.kind === 'outboxChanged') read();
    });
    return () => {
      disposed = true;
      stop();
    };
  }, [client, enabled]);
  return count;
}

async function adoptResult(call: Promise<SupervisorCallResult>): Promise<LeaseAdoptResult> {
  const result = await call;
  return result.kind === 'ok' ? { kind: 'ok' } : { kind: 'error', message: result.message };
}

/**
 * The left sidebar's Supervisor: loads the panel snapshot, folds in panel.* events through the
 * shared reducer and composes the shared PanelSurface. Until the backend answers (older build,
 * no hub) it shows the setup state instead of failing; writes the build lacks report failure.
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
  const [readError, setReadError] = useState<string | null>(null);
  // A read the holder of a standby refused because it is out of reach; the banner says why.
  const [readFailure, setReadFailure] = useState<HolderFailure | null>(null);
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
    let stale = false;
    load()
      .then(
        (initial) => {
          stale = isStale();
          if (!disposed && !stale) {
            setReadError(null);
            setReadFailure(null);
            setReadKey(leaseKeyNowRef.current);
            setHeardAtMs(nowRef.current());
          }
          return initial;
        },
        (error: unknown) => {
          stale = isStale();
          if (!disposed && !stale) {
            setReadError(READ_ERROR);
            setReadFailure(holderFailureOf(error));
          }
          return emptyPanelSnapshot();
        },
      )
      .then((initial) => {
        if (disposed) return;
        loaded = true;
        const pending = early.splice(0);
        if (stale) setSnapshot((current) => (current ? pending.reduce(applyPanelEvent, current) : current));
        else setSnapshot(pending.reduce(applyPanelEvent, initial));
      });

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
    loadRef.current().then(
      (next) => {
        if (reloadSeq.current !== seq) return;
        setSnapshot(next);
        setReadError(null);
        setReadFailure(null);
        setReadKey(leaseKeyNowRef.current);
        setHeardAtMs(nowRef.current());
      },
      (error: unknown) => {
        if (reloadSeq.current !== seq) return;
        setReadError(READ_ERROR);
        setReadFailure(holderFailureOf(error));
      },
    );
    refreshPrs();
  }, [refreshPrs]);


  // A write the holder of a standby refused because it is out of reach turns the view read-only
  // and reads the hub again, the same as a refused read.
  const refreshHubRef = useRef(refreshHub);
  refreshHubRef.current = refreshHub;
  // A resync naming one session says only that row is stale: the lease and the holder view did
  // not change, so only the panel is read again.
  resyncRef.current = (event) => {
    if (!event.sessionRef) void refreshHubRef.current();
    reload();
  };
  const onHolderFailure = useCallback((failure: HolderFailure) => {
    setReadFailure(failure);
    void refreshHubRef.current();
  }, []);
  const actions = useMemo(
    () => watchHolderFailures(actionsFor({ openSession: onFocusSession, onChanged: reload }), onHolderFailure),
    [actionsFor, onFocusSession, reload, onHolderFailure],
  );
  const unifiedClient = useMemo(
    () => watchClientHolderFailures(unifiedClientProp, onHolderFailure),
    [unifiedClientProp, onHolderFailure],
  );
  const triagePort = useMemo(() => triagePortFor({ onChanged: reload }), [triagePortFor, reload]);
  const triage = useSessionTriage(triagePort, snapshot?.sessions);
  const { apply: applyTriage } = triage;
  const [defaultVoicePort] = useState<VoiceCallPort | null>(() => (voicePortProp === undefined ? desktopVoicePort() : null));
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
  // previous holder's panel, read time and failure are dropped and the panel is read again.
  const leaseKey = `${hub.hub.role ?? ''}:${holderMachineId ?? ''}`;
  leaseKeyNowRef.current = leaseKey;
  const fromRead = readKey === leaseKey;
  const leaseKeyRef = useRef(leaseKey);
  useEffect(() => {
    if (leaseKeyRef.current === leaseKey) return;
    leaseKeyRef.current = leaseKey;
    setHeardAtMs(null);
    setReadFailure(null);
    reload();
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
  // screen read-only. A routine events reconnect is neither, so it never flashes the banner.
  const holderShown = showsHolderSupervisor(hub.hub);
  // A bot read on the machine that holds it: nothing is queued here for it, and what only this
  // computer's hub offers is not shown. It has no holder view here, so its own refused read is
  // what says the holder is out of reach.
  const awayBot = bot?.heldBy ? bot.name : null;
  const holder = bot?.heldBy ?? holderName(hub.hub);
  const holderFailure = holderShown ? (readFailure ?? hub.hub.holderView?.error ?? null) : awayBot ? readFailure : null;
  // The base view (the holder's last one read while this panel has none of its own, else this
  // panel's read), with the owner's pending triage marks painted on.
  // Before anything was read from another machine's bot, the empty view would offer to turn it on.
  const unread = hubPending || (awayBot !== null && readKey === null);
  const baseSnapshot = unread ? null : holderShown && !fromRead ? store.getLastPanelSnapshot(holderMachineId) : snapshot;
  const shownSnapshot = useMemo(() => (baseSnapshot ? applyTriage(baseSnapshot) : null), [baseSnapshot, applyTriage]);
  const shownReadError = holderFailure ? null : readError;
  const standbyCard = isStandbyRole(hub.hub.role) && !holderShown;
  const adopt = (goalIds: readonly string[]) => adoptResult(adoptArchived(goalIds));
  const lease = useStandbyLease(adopt);
  // While the holder is out of reach, sends wait in this machine's outbox; the banner counts them.
  const outboxCount = useQueuedOutboxCount(chat.client, holderFailure !== null);
  const retry = useCallback(() => {
    void refreshHub();
    reload();
  }, [refreshHub, reload]);
  // One time for the banner and the header: while the holder is out of reach it is when this
  // panel last read the holder, or, before any read here, when the hub last reached it.
  const holderTimeMs = holderFailure ? (fromRead ? heardAtMs : (hub.hub.holderView?.reachedAtMs ?? null)) : heardAtMs;
  const here = bot?.heldBy ?? 'This computer';
  const holderBanner = (variant: 'strip' | 'card') =>
    holderShown || (awayBot && holderFailure) ? (
      <HolderBanner
        holder={holder}
        failure={holderFailure}
        reachedAtMs={holderTimeMs}
        showingLast={shownSnapshot !== null}
        onRetry={retry}
        lease={lease}
        variant={variant}
        row={variant === 'card' ? { adoptable: hub.hub.adoptable ?? [] } : undefined}
        outboxCount={outboxCount}
        awayText={awayBot && holderFailure ? awayBotText(awayBot, holder, holderFailure) : undefined}
      />
    ) : null;
  // The voice call runs on this computer's hub, so a bot held elsewhere has none.
  const call = awayBot
    ? null
    : lastUnified && !holderFailure
      ? { view: lastUnified, client: unifiedClient, projectId: lastUnified.projects[0]?.projectId ?? null }
      : undefined;
  const sidebarChatClient = chatClient ?? (typeof isTauri === 'function' && isTauri() ? chat.client : null);
  const sidebarUsesChat =
    layout === 'sidebar' && Boolean(sidebarChatClient) && !standbyCard && Boolean(shownSnapshot && !shownSnapshot.setupRequired);
  const usesChatVoice = layout === 'workspace' || sidebarUsesChat;
  // Legacy actions.converse voice is only used when the fallback PanelSurface is mounted; chat surfaces
  // route voice directly through SupervisorChatClient.sendTurn.
  const voiceConversation = useVoiceConversation({
    port: usesChatVoice || awayBot ? null : resolvedVoicePort,
    send: (text) =>
      actions.converse(text, []).then((result) => (result.ok && result.reply ? result.reply.text : "")),
  });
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
  const chatHostId = holderMachineId ?? bot?.heldBy ?? chat.client.computer ?? 'local';
  // What serves the bot, null while that is not known. This computer is always 'here', in the panel
  // of a backend without bots and in a named bot's. For a bot hosted here only its hub tells: the bot
  // list may still name the previous holder, so it counts only for a hub that has answered and does
  // not know leases. The last word stays while the hub cannot be read. A panel without a listed bot
  // tells nothing: whose conversation it shows is not known.
  const heldHere = Boolean(hub.hub.role) && !isStandbyRole(hub.hub.role);
  const hubServing = heldHere || (holderMachineId && holderMachineId === bot?.hereId) ? 'here' : holderMachineId;
  const lastHubServing = useRef<string | null>(null);
  const hubAnswered = !hubPending && Boolean(hub.hub.role || holderMachineId || (store.supported() && !hub.hub.error));
  if (hubAnswered) lastHubServing.current = hubServing ?? (hub.hub.role ? null : listedServing(bot)) ?? lastHubServing.current;
  const serving = isUnlistedBot(sidebarMoodId) ? null : bot?.heldBy ? (bot.holderId ?? null) : lastHubServing.current;
  useServing(sidebarMoodId, chatView('desktop', layout !== 'workspace'), serving);

  if (layout === 'workspace') {
    const standby = standbyCard ? (
      <StandbyCard
        hub={hub.hub}
        here={here}
        adoptArchived={adopt}
      />
    ) : undefined;
    const offlineText = !holderFailure
      ? null
      : awayBot
        ? awayBotText(awayBot, holder, holderFailure)
        : holderFailureText(holderFailure.code, holder);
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
        connection={{
          updatedAtMs: holderTimeMs,
          error: shownSnapshot || !offlineText ? shownReadError : offlineText,
          onRetry: holderShown || awayBot ? retry : reload,
        }}
        trafficLightClearancePx={trafficLightClearancePx}
        holder={holderBanner('strip')}
        menuItems={holderShown ? holderMenuItems(hub.hub, lease) : undefined}
        readOnly={holderFailure !== null}
        visible={isVisible}
        chat={{
          ...chat,
          hostId: chatHostId,
          serving,
          ...(awayBot && holderFailure ? { holderUnavailableReason: awayBotText(awayBot, holder, holderFailure) } : {}),
        }}
      />
    );
  }

  if (sidebarUsesChat && sidebarChatClient && shownSnapshot && sidebarView) {
    const readOnlySidebar = holderFailure !== null;
    const { feedback: sidebarFeedback } = sidebarControls;
    const sessionByRef = new Map(shownSnapshot.sessions.map((session) => [session.sessionRef, session] as const));
    const decisionItems: DecisionShelfItem[] = sidebarView.decisions.map((decision) => ({
      id: `decision:${decision.promptId}`,
      label: decision.sessionTitle
        ? `${decision.sessionTitle}${decision.hostLabel ? ` · ${decision.hostLabel}` : ''}`
        : 'Needs your answer',
      tone: decision.blocking ? 'danger' : 'warning',
      kind: decision.origin === 'inboxAsk' || decision.origin === 'inboxSecret' ? 'question' : 'approval',
      content: (
        <fieldset disabled={readOnlySidebar} className="m-0 min-w-0 border-0 p-0">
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
            <SupervisorEvent label={label} tone={row.waiting ? 'warning' : undefined} atMs={atMs} disabled={readOnlySidebar}>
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
            <SupervisorEvent label="working on it" atMs={entry.createdAtMs} disabled={readOnlySidebar}>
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
          <SupervisorEvent compact disabled={readOnlySidebar}>
            <ol className="flex flex-col">
              <LogLine line={logLine(entry, tick)} onUndo={undo} />
            </ol>
          </SupervisorEvent>
        ),
      })),
    ];
    const sidebarBanner = (
      <>
        {shownReadError ? (
          <p role="alert" data-testid="supervisor-read-error" className="flex items-center gap-2 text-xs text-status-warning">
            <span className="min-w-0 flex-1">{shownReadError}</span>
            <button
              type="button"
              onClick={holderShown ? retry : reload}
              className="shrink-0 rounded-md px-2 py-1 font-medium text-chat-foreground hover:bg-chat-row-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
            >
              Try again
            </button>
          </p>
        ) : null}
        <LeaseNotices hub={hub.hub} here={here} />
        {holderBanner('card')}
        <FeedbackLine feedback={sidebarFeedback} />
        {sidebarView.paused ? (
          <PausedNotice disabled={sidebarControls.pausing || readOnlySidebar} onResume={() => void sidebarControls.togglePause()} />
        ) : null}
        {sidebarView.unsupervisedHosts ? <UnsupervisedNotice text={sidebarView.unsupervisedHosts} /> : null}
        <BlockerSummary blockers={sidebarView.blockers.filter((line) => line.kind === 'stalled')} onOpen={(ref) => actions.openSession(ref)} />
      </>
    );
    const sidebarHeaderActions = (
      <>
        {call ? <SupervisorCallButton variant="icon" view={call.view} client={call.client} projectId={call.projectId} /> : null}
        <Button
          type="button"
          size="sm"
          variant="ghost"
          data-testid="supervisor-details-toggle"
          aria-label="Supervisor details"
          aria-expanded={sidebarDetailsOpen}
          title="Activity, memory and harnesses"
          onClick={() => setSidebarDetailsOpen((open) => !open)}
          className={cn(
            'h-7 w-7 p-0 text-chat-foreground-secondary hover:bg-chat-row-hover hover:text-chat-foreground',
            sidebarDetailsOpen && 'bg-chat-row-hover text-chat-foreground',
          )}
        >
          <PanelRight aria-hidden className="size-4" />
        </Button>
        <OverflowMenu
          label="More supervisor actions"
          trigger={<Ellipsis aria-hidden className="size-4" />}
          items={[
            {
              label: sidebarView.paused ? SUPERVISOR_COPY.resume : SUPERVISOR_COPY.pause,
              icon: sidebarView.paused ? <Play aria-hidden className="size-3.5" /> : <Pause aria-hidden className="size-3.5" />,
              disabled: sidebarControls.pausing || readOnlySidebar,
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
          nowMs={tick}
          headerActions={sidebarHeaderActions}
          banner={sidebarBanner}
          feed={sidebarFeed}
          decisionItems={decisionItems}
          voicePort={awayBot || readOnlySidebar ? null : resolvedVoicePort}
          hostId={chatHostId}
          serving={serving}
          offline={readOnlySidebar}
          active={isVisible}
          readOnly={false}
          holderUnavailableReason={
            awayBot && holderFailure
              ? awayBotText(awayBot, holder, holderFailure)
              : readOnlySidebar
                ? SIDEBAR_CHAT_HOLDER_AWAY
                : null
          }
          className="min-h-0 flex-1"
        />
        <SupervisorSidePanel
          open={sidebarDetailsOpen}
          onOpenChange={setSidebarDetailsOpen}
          forceSheet
          client={sidebarChatClient}
          readOnly={readOnlySidebar}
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
        // Another computer holds the account supervisor lease and this one cannot show it: it
        // never offers to turn a second supervisor on, nor to move the one there is.
        <StandbyCard
          hub={hub.hub}
          here={here}
          adoptArchived={adopt}
        />
      ) : shownSnapshot ? (
        <div className="flex flex-col gap-3">
          {shownReadError ? (
            <p role="alert" data-testid="supervisor-read-error" className="flex items-center gap-2 text-status-warning">
              <span className="min-w-0 flex-1">{shownReadError}</span>
              <button
                type="button"
                onClick={holderShown ? retry : reload}
                className="shrink-0 rounded-md px-2 py-1 font-medium text-foreground hover:bg-accent focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
              >
                Try again
              </button>
            </p>
          ) : null}
          <LeaseNotices hub={hub.hub} here={here} />
          {holderBanner('card')}
          {call ? (
            <div data-testid="supervisor-call" className="flex min-h-9 items-center gap-2">
              <span className="text-muted-foreground">Talk to the supervisor</span>
              <SupervisorCallButton view={call.view} client={call.client} projectId={call.projectId} />
            </div>
          ) : null}
          {/* A read-only view disables every control of the panel at once. */}
          <PanelSurface snapshot={shownSnapshot} actions={actions} nowMs={tick} goals={goals} computerLabel={bot?.heldBy ?? 'this computer'} transcript={transcript} voiceConversation={awayBot ? undefined : voiceConversation} prLane={prLane} worktrees={worktrees} triage={triage} secretPort={triagePort} readOnly={holderFailure !== null} />
          <fieldset disabled={holderFailure !== null} className="m-0 min-w-0 border-0 p-0">
            <ProjectMemorySwitches actions={projectMemory} />
          </fieldset>
        </div>
      ) : holderShown || holderFailure ? (
        <div className="flex flex-col gap-3">
          <LeaseNotices hub={hub.hub} here={here} />
          {holderBanner('card')}
          {holderFailure ? null : <p className="text-muted-foreground">Loading supervisor…</p>}
        </div>
      ) : (
        <p className="text-muted-foreground">Loading supervisor…</p>
      )}
    </div>
  );
}
