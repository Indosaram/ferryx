import { useCallback, useContext, useEffect, useMemo, useRef, useState } from 'react';
import { SidebarSupervisorVisibilityContext } from '../sidebar/SidebarView';

import type { PanelActions } from '../../lib/supervisorPanel/actions';
import type { PanelEvent, PanelSnapshot, SessionRef } from '../../lib/supervisorPanel/contract';
import { desktopPanelActions } from '../../lib/supervisorPanel/desktopActions';
import { emptyPanelSnapshot } from '../../lib/supervisorPanel/emptySnapshot';
import { applyPanelEvent } from '../../lib/supervisorPanel/model';
import { legacyGoalsBySession } from '../../lib/supervisorPanel/legacyGoals';
import { loadDesktopTranscriptPage, type TranscriptPageLoader } from '../../lib/supervisorPanel/transcript';
import { useTranscript } from '../../lib/supervisorPanel/useTranscript';
import { adoptArchivedGoals, desktopUnifiedClient, getLastPanelSnapshot, getLastUnifiedSupervisor, moveSupervisorHere, refreshSupervisor, rememberPanelSnapshot, useSupervisor } from '../../lib/supervisor';
import { SupervisorCallButton } from '../supervisor/SupervisorCallButton';
import { isStandbyRole } from '../../lib/supervisorModel';
import type { SupervisorCallResult, SupervisorMoveResult } from '../../lib/unifiedSupervisor';
import { getSupervisorPanel, getSupervisorPrs, listWorktrees, onSupervisorPanelEvent } from '../../lib/tauri';
import type { PrLane } from '../../lib/supervisorPanel/contract';
import type { WorktreeOnBranch } from '../../lib/supervisorPanel/prLane';
import { DesktopSupervisorWorkspace } from './DesktopSupervisorWorkspace';
import { HolderBanner, holderFailureOf, holderFailureText, holderMenuItems, holderName, showsHolderSupervisor, type HolderFailure } from './HolderBanner';
import { LeaseNotices, StandbyCard, useStandbyLease, type LeaseAdoptResult } from './LeaseStatus';
import { PanelSurface } from './PanelSurface';
import { desktopVoicePort } from '../../lib/voiceCallPort';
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
  now?: () => number;
  loadTranscript?: TranscriptPageLoader;
  /** The supervisor lease writes; the defaults are the daemon's move and adopt commands. */
  moveHere?: (force: boolean) => Promise<SupervisorMoveResult>;
  adoptArchived?: (goalIds: readonly string[]) => Promise<SupervisorCallResult>;
  /** Reads the hub snapshot again (a standby's holder view with it); the default is the daemon's. */
  refreshHub?: () => Promise<void>;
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
  /** Whether the supervisor panel is currently shown; defaults to sidebar visibility (true standalone). */
  visible?: boolean;
  /** Desktop dedicated Supervisor rail tab uses the full 2-column workspace layout; sidebar stays compact. */
  layout?: 'sidebar' | 'workspace';
  /** Horizontal macOS traffic-light clearance (px) in the workspace header when sitting beside the rail. */
  trafficLightClearancePx?: number;
};

const READ_ERROR = "Couldn't read the supervisor.";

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
  now = Date.now,
  loadTranscript = loadDesktopTranscriptPage,
  moveHere = moveSupervisorHere,
  adoptArchived = adoptArchivedGoals,
  refreshHub = refreshSupervisor,
  projectMemory = desktopProjectMemoryActions,
  loadPrs = getSupervisorPrs,
  loadWorktrees,
  workspaceId = null,
  registeredWorkspaceId,
  visible,
  layout = 'sidebar',
  trafficLightClearancePx = 0,
}: SupervisorPanelHostProps) {
  const sidebarVisible = useContext(SidebarSupervisorVisibilityContext);
  const isVisible = visible ?? sidebarVisible;
  const [snapshot, setSnapshot] = useState<PanelSnapshot | null>(null);
  const [prLane, setPrLane] = useState<PrLane | null>(null);
  const [worktrees, setWorktrees] = useState<readonly WorktreeOnBranch[]>([]);
  const [tick, setTick] = useState(() => now());
  // When the panel last heard from the supervisor, and whether the last read failed.
  const [heardAtMs, setHeardAtMs] = useState<number | null>(null);
  const [readError, setReadError] = useState<string | null>(null);
  // A read the holder of a standby refused because it is out of reach; the banner says why.
  const [readFailure, setReadFailure] = useState<HolderFailure | null>(null);
  // Whether what is in `snapshot` was read in this mount, not the empty fallback of a failed read.
  const [fromRead, setFromRead] = useState(false);
  const nowRef = useRef(now);
  nowRef.current = now;
  const loadRef = useRef(load);
  loadRef.current = load;
  const reloadSeq = useRef(0);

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

    load()
      .then(
        (initial) => {
          if (!disposed) {
            setReadError(null);
            setReadFailure(null);
            setFromRead(true);
            setHeardAtMs(nowRef.current());
          }
          return initial;
        },
        (error: unknown) => {
          if (!disposed) {
            setReadError(READ_ERROR);
            setReadFailure(holderFailureOf(error));
          }
          return emptyPanelSnapshot();
        },
      )
      .then((initial) => {
        if (disposed) return;
        loaded = true;
        setSnapshot(early.reduce(applyPanelEvent, initial));
        early.length = 0;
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
        setFromRead(true);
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

  useEffect(() => {
    if (fromRead && snapshot) rememberPanelSnapshot(snapshot);
  }, [fromRead, snapshot]);

  const actions = useMemo(
    () => actionsFor({ openSession: onFocusSession, onChanged: reload }),
    [actionsFor, onFocusSession, reload],
  );
  const [voicePort] = useState(() => desktopVoicePort());
  const voiceConversation = useVoiceConversation({
    port: voicePort,
    send: (text) =>
      actions.converse(text, []).then((result) => (result.ok && result.reply ? result.reply.text : "")),
  });

  // Legacy lanes are a property of their session: the hub snapshot is read only to find which
  // sessions carry a goal and whether it is paused.
  const { snapshot: hub } = useSupervisor();
  // The call reads the supervisor through the daemon the same way the panel does; before the
  // first unified view arrives there is nothing to talk to, so no button is offered.
  const lastUnified = getLastUnifiedSupervisor();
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
  const holder = holderName(hub.hub);
  const holderFailure = holderShown ? (readFailure ?? hub.hub.holderView?.error ?? null) : null;
  const shownSnapshot = holderShown && !fromRead ? getLastPanelSnapshot() : snapshot;
  const shownReadError = holderFailure ? null : readError;
  const standbyCard = isStandbyRole(hub.hub.role) && !holderShown;
  const adopt = (goalIds: readonly string[]) => adoptResult(adoptArchived(goalIds));
  const lease = useStandbyLease(holder, moveHere, adopt);
  const retry = useCallback(() => {
    void refreshHub();
    reload();
  }, [refreshHub, reload]);
  const holderBanner = (variant: 'strip' | 'card') =>
    holderShown ? (
      <HolderBanner
        holder={holder}
        failure={holderFailure}
        reachedAtMs={heardAtMs ?? hub.hub.holderView?.reachedAtMs ?? null}
        showingLast={shownSnapshot !== null}
        onRetry={retry}
        lease={lease}
        variant={variant}
        row={variant === 'card' ? { canMove: hub.hub.available, adoptable: hub.hub.adoptable ?? [] } : undefined}
      />
    ) : null;
  const call =
    lastUnified && !holderFailure
      ? { view: lastUnified, client: desktopUnifiedClient, projectId: lastUnified.projects[0]?.projectId ?? null }
      : undefined;

  if (layout === 'workspace') {
    const standby = standbyCard ? (
      <StandbyCard
        hub={hub.hub}
        here="This computer"
        moveHere={moveHere}
        adoptArchived={adopt}
      />
    ) : undefined;
    const offlineText = holderFailure ? holderFailureText(holderFailure.code, holder) : null;
    return (
      <DesktopSupervisorWorkspace
        snapshot={shownSnapshot}
        actions={actions}
        nowMs={tick}
        computerLabel="this computer"
        standby={standby}
        lease={<LeaseNotices hub={hub.hub} here="This computer" />}
        prLane={prLane}
        worktrees={worktrees}
        projectMemory={projectMemory}
        call={call}
        transcript={transcript}
        voiceConversation={voiceConversation}
        connection={{
          updatedAtMs: heardAtMs,
          error: shownSnapshot || !offlineText ? shownReadError : offlineText,
          onRetry: holderShown ? retry : reload,
        }}
        trafficLightClearancePx={trafficLightClearancePx}
        holder={holderBanner('strip')}
        menuItems={holderShown ? holderMenuItems(hub.hub, lease) : undefined}
        readOnly={holderFailure !== null}
      />
    );
  }

  return (
    <div
      data-testid="supervisor-panel"
      className="min-h-0 flex-1 overflow-y-auto px-3 pb-3 pt-1 text-xs scrollbar-sleek"
    >
      {standbyCard ? (
        // Another computer holds the account supervisor lease and this one cannot show it: it
        // never offers to turn a second supervisor on, only to move the one there is.
        <StandbyCard
          hub={hub.hub}
          here="This computer"
          moveHere={moveHere}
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
          <LeaseNotices hub={hub.hub} here="This computer" />
          {holderBanner('card')}
          {call ? (
            <div data-testid="supervisor-call" className="flex min-h-9 items-center gap-2">
              <span className="text-muted-foreground">Talk to the supervisor</span>
              <SupervisorCallButton view={call.view} client={call.client} projectId={call.projectId} />
            </div>
          ) : null}
          {/* A read-only view disables every control of the panel at once. */}
          <fieldset disabled={holderFailure !== null} data-testid="supervisor-panel-body" className="m-0 flex min-w-0 flex-col gap-3 border-0 p-0">
            <PanelSurface snapshot={shownSnapshot} actions={actions} nowMs={tick} goals={goals} computerLabel="this computer" transcript={transcript} voiceConversation={voiceConversation} prLane={prLane} worktrees={worktrees} />
            <ProjectMemorySwitches actions={projectMemory} />
          </fieldset>
        </div>
      ) : holderShown ? (
        <div className="flex flex-col gap-3">
          <LeaseNotices hub={hub.hub} here="This computer" />
          {holderBanner('card')}
          {holderFailure ? null : <p className="text-muted-foreground">Loading supervisor…</p>}
        </div>
      ) : (
        <p className="text-muted-foreground">Loading supervisor…</p>
      )}
    </div>
  );
}
