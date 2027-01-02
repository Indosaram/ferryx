import {
  type DragEndEvent,
  DragOverlay,
  type DragStartEvent,
  DndContext,
  KeyboardSensor,
  PointerSensor,
  useSensor,
  useSensors,
} from "@dnd-kit/core";
import {
  arrayMove,
  SortableContext,
  sortableKeyboardCoordinates,
  verticalListSortingStrategy,
} from "@dnd-kit/sortable";
import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState, useSyncExternalStore, type MouseEvent } from "react";
import { toast } from "sonner";

import { toastError } from "../lib/toastError";
import type { PlainError } from "../lib/userFacingError";
import { ErrorNote } from "./ui/ErrorNote";

import type { ActivitySummary } from "../lib/activity";
import type { AttentionItem } from "../lib/attentionTypes";
import { projectRootWorktree } from "../lib/projectIdentity";
import { groupProjects } from "../lib/projectGrouping";
import { deduplicateSidebarProjects } from "./sidebar/sidebarDedup";
import { isPairedWorkspaceId, isRemoteWorkspaceId } from "../lib/remoteProject";
import { useSshHosts } from "../lib/sshHosts";
import type { RemoteContext } from "../lib/machineNavigation";
import { remoteHostStore } from "../state/remoteHostStore";
import { isMacShortcutPlatform } from "../lib/shortcuts";

const SIDEBAR_POINTER_SENSOR_OPTIONS = { activationConstraint: { distance: 5 } };
const SIDEBAR_KEYBOARD_SENSOR_OPTIONS = { coordinateGetter: sortableKeyboardCoordinates };
import {
  declaredLaneLifecycleTransport,
  clampSidebarWidth,
  importLocalWorktreeOrderOnce,
  loadCollapsedProjects,
  loadCollapseOverrides,
  loadSidebarWidth,
  loadSidebarWidthForMode,
  loadWorktreeOrder,
  DEFAULT_SIDEBAR_RANGE,
  SIDEBAR_RANGE_BY_MODE,
  SUPERVISOR_SIDEBAR_RANGE,
  persistCollapsedProjects,
  persistCollapseOverrides,
  dropCollapseOverrides,
  persistSidebarWidth,
  persistWorktreeOrder,
  persistWorktreeOrderFallback,
  persistLaneOrder,
  saveSidebarWidthForMode,
  subscribeSidebarPersistence,
  localWorktreeOrderImported,
  type ActivityMode,
  type LaneOwner,
  type SidebarLaneLifecycle,
  type WorktreeOrder,
} from "../lib/sidebarPersistence";
import {
  classifyWorktreeOrderError,
  createOutboxEntry,
  overlayOutboxOnLaneOrder,
  projectOutboxEntry,
  worktreeOrderAlertText,
  type PendingWorktreeOrderEntry,
  type WorktreeReorderIntent,
} from "../lib/worktreeOrderOutbox";
import { laneOwnerLookup } from "../lib/accountProjectIdentity";
import { useWorkspaceViews, workspaceViewStore } from "../state/workspaceViewSync";
import { accountMachines, localOrdersByOwner, ownerRowKey } from "./sidebar/ownerOrder";
import {
  SIDEBAR_COLLAPSED_PROJECTS_STORAGE_KEY,
  SIDEBAR_WIDTH_STORAGE_KEY,
  SIDEBAR_WORKTREE_ORDER_STORAGE_KEY,
} from "../lib/storageKeys";
import { resetAgentState, type RegisteredProject, type WorkspaceAction } from "../lib/tauri";
import { getWorkspaceSnapshot, setWorkspaceSnapshot } from "../state/workspaceSnapshotCache";
import type { ActiveAgent, DirtyState, Worktree } from "../lib/types";
import { worktreeIdentity, type WorktreeIdentity } from "../lib/types";
import { WorktreeCheckpointsPopover } from "./WorktreeCheckpointsPopover";
import { worktreeLabel } from "./sidebar/sidebarLabels";
import type { LaneLifecycleAction } from "../state/workspaceStore";
import { SidebarDragRow } from "./sidebar-dnd/SidebarDragRow";
import { sidebarCollisionDetection } from "./sidebar-dnd/sidebarCollision";
import { pruneWorktreeOrder, readSidebarDragData, worktreeOrdersEqual, type SidebarDragData } from "./sidebar-dnd/sidebarDragData";
import { computeWorktreeReorder, machineBlockTiersByKey, resolveDragTargetGroup, worktreeLifecycleTier } from "./sidebar-dnd/worktreeReorder";
import { projectSortableId, SortableProjectSection } from "./sidebar-dnd/SortableProjectSection";
import { SupervisorBotHost } from "./supervisorBots/SupervisorBotHost";
import { isStandaloneRemoteGroup, projectDisplayLabel, projectHostLabel } from "./sidebar/sidebarLabels";
import { worktreeActivityKey, hubOrdersByOwner, isPinnedLane, laneOrderScope, orderRowsByHolder, worktreeLifecycleKey, sidebarLiveState, type SidebarProjectNode, type SidebarRowLive, type SidebarWorktreeNode } from "./sidebar/sidebarModel";
import { applyWorktreeOrder, effectiveCollapsedGroupIds, emptyProjectGroupIds, groupAccountKeys, groupWorktreesByProject, initialCollapsedProjects, recordCollapseOverrides, seedCollapsedProjects } from "./sidebar/sidebarRows";
import { liveAccountCollapse, useAccountCollapse } from "./sidebar/useAccountCollapse";
import { SidebarProjectHeader } from "./sidebar/SidebarProjectHeader";
import { agentStatesByPath, useSidebarModel } from "./sidebar/useSidebarModel";
import type { SidebarSyncStatus } from "./sidebar/sidebarSyncStatus";
import { sidebarSessionSignals } from "./sidebar/sidebarSessionSignals";
import { supervisorTypingIn } from "./sidebar/sidebarSupervisor";
import { SidebarView, type SidebarReorder } from "./sidebar/SidebarView";
import { InboxPopover } from "./sidebar/InboxPopover";
import type { SidebarViewId } from "./sidebar/SidebarViewTabs";
import { SidebarWorktreeRow } from "./sidebar/SidebarWorktreeRow";
import { SidebarHoverCardDndMonitor, SidebarHoverCardProvider } from "./sidebar/SidebarHoverCard";
import type { SectionId } from "./settings/types";
import { openProjectMenu } from "./sidebarProjectMenu";
import { agentsByWorktreePath, isSameWorktreePath, ownedWorktreeRow, SortableWorktreeRow, WorktreeRow, worktreeListRowProps, worktreeSortableId, worktreeUnavailableReason, type WorktreeRowHoverPreloadProps } from "./WorktreeList";
import { getSupervisorSnapshot, startSupervisorFeed, subscribeSupervisorSnapshot } from "../lib/supervisor";
import { nextSupervisionExpiry } from "../lib/supervisorModel";
import { preloadWorkspaceSnapshots } from "../state/workspaceRestore";
import { useStartupSettled } from "../state/startupSettled";
import { SIDEBAR_HOVER_PRELOAD_DELAY_MS } from "./sidebar/SidebarHoverCard";

/**
 * `useSupervisor` without the mount-time fetch: the supervisor feed is a secondary query, so it
 * starts only once startup has settled. The snapshot store and expiry clock behave the same.
 */
function useSettledSupervisor(settled: boolean) {
  const snapshot = useSyncExternalStore(subscribeSupervisorSnapshot, getSupervisorSnapshot, getSupervisorSnapshot);
  const [now, setNow] = useState(() => Date.now());
  useEffect(() => {
    if (settled) void startSupervisorFeed();
  }, [settled]);
  useEffect(() => {
    setNow(Date.now());
  }, [snapshot]);
  useEffect(() => {
    const expiry = nextSupervisionExpiry(snapshot, now);
    if (expiry === null) return;
    const timer = setTimeout(() => setNow(Date.now()), expiry - now + 16);
    return () => clearTimeout(timer);
  }, [snapshot, now]);
  return { snapshot, now };
}

export {
  SIDEBAR_COLLAPSED_PROJECTS_STORAGE_KEY,
  SIDEBAR_WIDTH_STORAGE_KEY,
  SIDEBAR_WORKTREE_ORDER_STORAGE_KEY,
};
const SIDEBAR_KEYBOARD_STEP = 16;
const noop = () => undefined;

type SidebarProps = {
  open?: boolean;
  isMac?: boolean;
  projects?: RegisteredProject[];
  activeProjectId?: string;
  /** The active workspace the backend registry accepted; absent while unregistered. */
  registeredProjectId?: string | null;
  worktrees: Worktree[];
  inactiveProjectWorktrees?: Record<string, Worktree[]>;
  emptyWorkspaceIds?: readonly string[];
  protectedWorkspaceIds?: ReadonlySet<string>;
  agents: ActiveAgent[];
  activePath: string;
  statuses?: Record<string, DirtyState | undefined>;
  unreadWorktreePaths?: Record<string, boolean>;
  activityByWorktreePath?: Record<string, ActivitySummary | undefined>;
  activityByWorktreeKey?: Record<string, ActivitySummary | undefined>;
  /** Why the sidebar is not synced (`sidebarSyncStatus`); the footer names it. Absent when synced. */
  syncStatus?: SidebarSyncStatus;
  /**
   * The server-owned section order (`workspaceId -> lifecycle keys`). A workspace it names is
   * ordered by the server and never by `localStorage` again, so a drag survives a restart.
   */
  laneOrder?: Readonly<Record<string, readonly string[]>>;
  /** Reload the store-owned order after a drag write finishes, including a refused write. */
  onRefreshLaneOrder?: () => Promise<void>;
  /** App-global local fallback worktree order held in `workspaceStore` (pre-import / non-hub). */
  localWorktreeOrder?: WorktreeOrder;
  /** App-global reorder error text surfaced by the durable outbox in `workspaceStore`. */
  laneOrderError?: string | null;
  /** App-global reorder handler backed by the durable per-group outbox in `workspaceStore`. */
  onReorderWorktrees?: (intent: WorktreeReorderIntent) => void;
  /** Each row's server state and folded pin set, keyed by lifecycle key. */
  laneLifecycles?: Readonly<Record<string, SidebarLaneLifecycle>>;
  /**
   * Each project's lane owner (`laneOwnersOf`), present once the holder answered with key format
   * 2: rows are then keyed by their owning machine and each group is ordered under
   * `groupSectionId`. Absent, every key and section id is the legacy one.
   */
  laneOwners?: Readonly<Record<string, LaneOwner>>;
  /**
   * Pin / settle / snooze / archive one row. The Sidebar names the action; the 5 s undo window
   * and the server write live in the store, so a cancelled action never reaches this call.
   */
  onLaneAction?: (worktree: Worktree, action: LaneLifecycleAction) => void;
  onReorderProjects?: (orderedWorkspaceIds: string[]) => void;
  onAddProject?: () => void;
  onRemoveProject?: (project: RegisteredProject) => void;
  onSelectWorktree: (worktree: Worktree) => void;
  onCreateWorktree: (project?: RegisteredProject) => void;
  onDeleteWorktree?: (worktree: Worktree) => void;
  onResetAgentState?: (worktree: Worktree) => void;
  onManageDisk?: (project: RegisteredProject) => void;
  onOpenHistory?: (project: RegisteredProject) => void;
  workspaceActionsByProject?: Readonly<Record<string, readonly WorkspaceAction[]>>;
  onRunWorkspaceAction?: (project: RegisteredProject, action: WorkspaceAction) => void;
  onOpenCommandPalette?: () => void;
  /** A remote context deep-links Settings > Remote to one machine (paired status slot). */
  onOpenSettings?: (section?: SectionId, remoteContext?: RemoteContext) => void;
  onOpenResources?: () => void;
  onToggle?: () => void;
  onHide?: () => void;
  /**
   * Focuses the terminal tab of a Supervisor panel row. The panel is the sidebar's default view
   * whenever this is set (App always sets it); a host without a focus target has no panel.
   */
  onFocusSupervisorSession?: (sessionRef: string) => void;
  /**
   * Asks the sidebar to make one project's rows visible: its group is expanded and the tree view
   * is selected. A new request carries a new id, so revealing the same project twice still applies.
   */
  revealGroupRequest?: { groupId: string; id: number } | null;
  /** Called once a reveal request has been applied, so the owner can drop it and never replay it. */
  onRevealGroupHandled?: () => void;
  /** Sidebar-embedded slot below the tree, used for persistent setup progress. */
  footerSlot?: React.ReactNode;
  /**
   * The Activity Bar mode whose drawer this is. Set by the desktop shell only: it selects that
   * mode's width range and its `ferryx.sidebar.width.<mode>` key. Absent (a standalone sidebar,
   * the remote client) keeps the historical single width and ranges.
   */
  widthMode?: ActivityMode;
  /**
   * The view the shell shows. Set together with `hideViewTabs` by the desktop Activity Bar, which
   * is the view switch there; when absent the tabs pick the view themselves.
   */
  view?: SidebarViewId;
  /** Hides the Supervisor/Worktrees tabs; the desktop rail replaces them. Never owned by the view. */
  hideViewTabs?: boolean;
  /**
   * Hides shell-level controls owned by the desktop Activity Bar (collapse sidebar, system
   * resources, and the footer settings button) while keeping `onOpenSettings` available for
   * paired-machine slot deep-links.
   */
  hideRailControls?: boolean;
  /**
   * Explicit horizontal macOS traffic-light clearance (px) inside the sidebar titlebar. Set by the
   * desktop shell when a narrow Activity Bar sits to the left and leaves an overhang; omitted
   * falls back to `isMac ? 72 : 0`.
   */
  trafficLightClearancePx?: number;
  /** The project and worktree on screen, shown under the titlebar. */
  contextChip?: React.ReactNode;
  /** Decisions waiting on the owner, shown on the titlebar's Inbox button. */
  inboxCount?: number;
  inboxItems?: readonly AttentionItem[];
  onFocusInboxItem?: (item: AttentionItem) => void;
  onAcknowledgeInboxItem?: (item: AttentionItem) => void;
  onAcknowledgeAllInbox?: () => void;
  /** Optional controlled per-machine `> N worktrees` expansion set preserved across drawer toggles. */
  openMachines?: ReadonlySet<string>;
  onOpenMachinesChange?: (openMachines: ReadonlySet<string>) => void;
  /** Synchronizes the live sidebar tree state with `Cmd+1..9` and `ShortcutHints`. */
  onShortcutViewChange?: (view: SidebarShortcutViewState | null) => void;
};

export type SidebarShortcutViewState = {
  readonly collapsedGroupIds: ReadonlySet<string>;
  readonly showWorktrees: boolean;
  readonly openMachines: ReadonlySet<string>;
  readonly filterQuery: string;
  readonly worktreeOrder: WorktreeOrder;
  readonly laneOrder?: Readonly<Record<string, readonly string[]>>;
};

/**
 * Desktop container around the shared SidebarView: it owns persistence (width, order, collapsed
 * set), resize, drag-and-drop and the native menus, and feeds the view a SidebarModel.
 */
export function Sidebar({
  open = true,
  isMac = isMacShortcutPlatform(),
  projects = [],
  activeProjectId,
  registeredProjectId,
  worktrees,
  inactiveProjectWorktrees,
  emptyWorkspaceIds,
  protectedWorkspaceIds,
  agents,
  activePath,
  statuses = {},
  unreadWorktreePaths,
  activityByWorktreePath,
  activityByWorktreeKey,
  syncStatus,
  laneOrder,
  onRefreshLaneOrder,
  localWorktreeOrder,
  laneOrderError: laneOrderErrorProp,
  onReorderWorktrees,
  laneLifecycles,
  laneOwners,
  onLaneAction,
  onReorderProjects = noop,
  onAddProject = noop,
  onRemoveProject,
  onSelectWorktree,
  onCreateWorktree,
  onDeleteWorktree = noop,
  onResetAgentState,
  onManageDisk,
  onOpenHistory,
  workspaceActionsByProject,
  onRunWorkspaceAction,
  onOpenSettings,
  onOpenResources,
  onToggle,
  onHide,
  onFocusSupervisorSession,
  revealGroupRequest,
  onRevealGroupHandled,
  footerSlot,
  widthMode,
  view,
  hideViewTabs = false,
  hideRailControls = false,
  trafficLightClearancePx,
  contextChip,
  inboxCount = 0,
  inboxItems,
  onFocusInboxItem,
  onAcknowledgeInboxItem,
  onAcknowledgeAllInbox,
  openMachines: controlledOpenMachines,
  onOpenMachinesChange,
  onShortcutViewChange,
}: SidebarProps) {
  // The autonomy panel is the sidebar's Supervisor view: it opens by default and is not behind
  // advanced features. The project tree is the other view; the Inbox is a popup, not a view.
  const panelMode = onFocusSupervisorSession !== undefined;
  const widthRange = widthMode
    ? SIDEBAR_RANGE_BY_MODE[widthMode]
    : panelMode ? SUPERVISOR_SIDEBAR_RANGE : DEFAULT_SIDEBAR_RANGE;
  const [chosenView, setChosenView] = useState<SidebarViewId>(panelMode ? "supervisor" : "worktrees");
  const sidebarView: SidebarViewId = panelMode ? view ?? chosenView : "worktrees";
  const [inboxOpen, setInboxOpen] = useState(false);
  const [checkpointsTarget, setCheckpointsTarget] = useState<{
    readonly workspaceId: string;
    readonly worktree: WorktreeIdentity;
    readonly label: string;
  } | null>(null);
  const dragRef = useRef<{ startX: number; startWidth: number } | null>(null);
  const [resizing, setResizing] = useState(false);
  const loadWidth = useCallback(
    () => (widthMode ? loadSidebarWidthForMode(widthMode) : loadSidebarWidth(widthRange)),
    [widthMode, widthRange],
  );
  const saveWidth = useCallback(
    (next: number) => (widthMode ? saveSidebarWidthForMode(widthMode, next) : persistSidebarWidth(next, widthRange)),
    [widthMode, widthRange],
  );
  const [width, setWidth] = useState(loadWidth);
  const widthRef = useRef(width);
  widthRef.current = width;
  // Each mode remembers its own width, so switching the Activity Bar restores that drawer's width
  // without the component remounting (remounting would drop filter, scroll and drag state).
  const loadedWidthMode = useRef(widthMode);
  useEffect(() => {
    if (loadedWidthMode.current === widthMode) return;
    loadedWidthMode.current = widthMode;
    const next = loadWidth();
    widthRef.current = next;
    setWidth(next);
  }, [loadWidth, widthMode]);
  // Standalone fallback state (only used when `<Sidebar>` is mounted without `onReorderWorktrees`,
  // or for account-document `moveMachine` refusals).
  const [standaloneWorktreeOrder, setStandaloneWorktreeOrder] = useState<WorktreeOrder>(loadWorktreeOrder);
  const worktreeOrder = localWorktreeOrder ?? standaloneWorktreeOrder;
  const worktreeOrderRef = useRef(worktreeOrder);
  worktreeOrderRef.current = worktreeOrder;
  const { views: ownerViews, orders: ownerOrders, unreadKeys: ownerUnreadKeys, unsentOrder, refusedOrder } = useWorkspaceViews();
  const [activeDrag, setActiveDrag] = useState<SidebarDragData | null>(null);
  const [moveMachineError, setMoveMachineError] = useState<PlainError | string | null>(null);
  const [standaloneOutbox, setStandaloneOutbox] = useState<Record<string, PendingWorktreeOrderEntry>>({});
  const standaloneOutboxRef = useRef(standaloneOutbox);
  standaloneOutboxRef.current = standaloneOutbox;
  const standaloneSyncedBase = useRef(new Map<string, { writeId: string; sectionId: string; baseSignature: string }>());
  const standaloneWrites = useRef(new Map<string, Promise<void>>());
  const previousLaneOrder = useRef(laneOrder);
  const laneOrderRef = useRef(laneOrder);
  laneOrderRef.current = laneOrder;
  const laneOrderError: PlainError | string | null = moveMachineError
    ?? (onReorderWorktrees ? (laneOrderErrorProp ?? null) : worktreeOrderAlertText(standaloneOutbox));
  useEffect(() => {
    if (onReorderWorktrees) return;
    const unsubLocal = subscribeSidebarPersistence(() => {
      setStandaloneWorktreeOrder(loadWorktreeOrder());
    });
    const onStorage = (event: StorageEvent) => {
      if (event.key === null || event.key.includes("worktreeOrder")) {
        setStandaloneWorktreeOrder(loadWorktreeOrder());
      }
    };
    window.addEventListener("storage", onStorage);
    return () => {
      unsubLocal();
      window.removeEventListener("storage", onStorage);
    };
  }, [onReorderWorktrees]);
  const menuAbortRef = useRef<AbortController | null>(null);
  useEffect(() => () => menuAbortRef.current?.abort(), []);
  const sensors = useSensors(
    useSensor(PointerSensor, SIDEBAR_POINTER_SENSOR_OPTIONS),
    useSensor(KeyboardSensor, SIDEBAR_KEYBOARD_SENSOR_OPTIONS),
  );

  const { hosts } = useSshHosts();
  const remoteState = useSyncExternalStore(remoteHostStore.subscribe, remoteHostStore.getState);
  const dedupedProjects = useMemo(
    () => deduplicateSidebarProjects(projects, hosts, remoteState, protectedWorkspaceIds),
    [projects, hosts, remoteState, protectedWorkspaceIds],
  );
  const projectGroups = useMemo(() => groupProjects(dedupedProjects), [dedupedProjects]);
  const emptyGroupIds = useMemo(
    () => emptyProjectGroupIds(projectGroups, emptyWorkspaceIds),
    [emptyWorkspaceIds, projectGroups],
  );

  // Accordion state is the set of *collapsed* groups. The container owns it and persists every
  // change (toggles, seeding of new projects, empty-group transitions) so the published model
  // (desktopSidebarSync) always matches what this sidebar shows. While the account document is the
  // source, the account's set is shown instead: an explicit toggle writes the document, and the
  // automatic changes below stay on this desktop as overrides of it (`useAccountCollapse`).
  const [collapsedProjects, setCollapsedProjects] = useState<Set<string>>(() =>
    initialCollapsedProjects({ stored: loadCollapsedProjects(), projects: dedupedProjects, activeProjectId, emptyGroupIds }));
  const accountCollapse = useAccountCollapse(projectGroups);
  const accountKeyOf = accountCollapse.view?.keyOf;
  const shownCollapsed = accountCollapse.collapsed ?? collapsedProjects;
  const projectGroupsRef = useRef(projectGroups);
  projectGroupsRef.current = projectGroups;
  // The automatic changes read the account live (`liveAccountCollapse`), so in the commit that
  // makes the document the source they already go to the account's overrides, never to the
  // signed-out set.
  const updateCollapsed = useCallback((update: (current: Set<string>) => Set<string>) => {
    const live = liveAccountCollapse();
    if (live) {
      const { view, account } = live;
      // Read storage, not the last render, so two changes in one commit both land.
      const groups = projectGroupsRef.current;
      const overrides = loadCollapseOverrides(view.accountId);
      const current = effectiveCollapsedGroupIds(groups, account, overrides);
      const next = update(current);
      if (next !== current) persistCollapseOverrides(view.accountId, recordCollapseOverrides(groups, account, overrides, next));
      return;
    }
    setCollapsedProjects((current) => {
      const next = update(current);
      if (next !== current) persistCollapsedProjects(next);
      return next;
    });
  }, []);
  // A reveal request outranks the persisted accordion state: the row that was just created has to
  // be visible, so its group is expanded and the tree view is shown. The id keeps two consecutive
  // reveals of the same project from collapsing into one no-op.
  useEffect(() => {
    if (!revealGroupRequest) return;
    const { groupId } = revealGroupRequest;
    updateCollapsed((current) => {
      if (!current.has(groupId)) return current;
      const next = new Set(current);
      next.delete(groupId);
      return next;
    });
    if (panelMode) setChosenView("worktrees");
    // The request is one-shot: the owner drops it here, so closing and reopening the sidebar later
    // cannot replay an old reveal over a group the user collapsed in the meantime.
    onRevealGroupHandled?.();
  }, [onRevealGroupHandled, panelMode, revealGroupRequest, updateCollapsed]);
  // A switch to or from the account's set starts the transitions over: in the account's set every
  // group that is empty now is newly empty, as every empty group starts collapsed on a mount.
  const collapseScope = accountCollapse.view?.accountId ?? null;
  const previousEmptyGroupIds = useRef<{ scope: string | null; ids: ReadonlySet<string> }>({ scope: null, ids: emptyGroupIds });
  useEffect(() => {
    const live = liveAccountCollapse();
    const scope = live?.view.accountId ?? null;
    const previous = previousEmptyGroupIds.current.scope === scope ? previousEmptyGroupIds.current.ids : new Set<string>();
    const newlyEmpty = [...emptyGroupIds].filter((id) => !previous.has(id));
    const restored = [...previous].filter((id) => !emptyGroupIds.has(id));
    previousEmptyGroupIds.current = { scope, ids: emptyGroupIds };
    if (newlyEmpty.length === 0 && restored.length === 0) return;
    if (live) {
      // A group that has rows again shows the account's state again, unless this desktop expanded
      // it on purpose meanwhile (a reveal of the row just created): only the empty collapse goes.
      if (newlyEmpty.length > 0) {
        updateCollapsed((current) => new Set([...current, ...newlyEmpty]));
      }
      const overrides = loadCollapseOverrides(live.view.accountId);
      dropCollapseOverrides(live.view.accountId, restored.filter((id) => overrides[id]?.collapsed === true));
      return;
    }
    updateCollapsed((current) => {
      const next = new Set(current);
      for (const id of newlyEmpty) next.add(id);
      for (const id of restored) next.delete(id);
      return next;
    });
  }, [collapseScope, emptyGroupIds, updateCollapsed]);
  const knownProjectsRef = useRef<Set<string> | null>(null);
  if (knownProjectsRef.current === null) {
    knownProjectsRef.current = new Set(projects.map((project) => project.workspaceId));
  }
  useEffect(() => {
    const known = knownProjectsRef.current ?? new Set<string>();
    knownProjectsRef.current = known;
    // Projects registered after mount inherit the same default as the initial seed. A project in
    // the account document has its state there, so the seed applies only to the ones without a key.
    const unseen = projects.filter((project) => !known.has(project.workspaceId));
    if (unseen.length === 0) return;
    for (const project of unseen) known.add(project.workspaceId);
    const live = liveAccountCollapse();
    const seeded = live ? unseen.filter((project) => live.view.keyOf(project) === null) : unseen;
    if (seeded.length === 0) return;
    updateCollapsed((current) => seedCollapsedProjects(current, seeded, activeProjectId));
  }, [activeProjectId, projects, updateCollapsed]);

  const toggleProject = useCallback((groupId: string) => {
    const toggle = (current: Set<string>) => {
      const next = new Set(current);
      if (next.has(groupId)) next.delete(groupId);
      else next.add(groupId);
      return next;
    };
    const live = liveAccountCollapse();
    const groups = projectGroupsRef.current;
    const group = groups.find((candidate) => candidate.groupId === groupId);
    // Every member's key: each viewer names the group by its own primary, so one key would miss
    // the viewer whose primary is another member.
    const keys = live && group ? groupAccountKeys(group, live.account.keyOf) : [];
    if (live && keys.length > 0) {
      const { view, account } = live;
      const collapsed = effectiveCollapsedGroupIds(groups, account, loadCollapseOverrides(view.accountId)).has(groupId);
      if (view.apply({ type: "setCollapsed", keys, collapsed: !collapsed })) {
        dropCollapseOverrides(view.accountId, [groupId]);
        return;
      }
    }
    updateCollapsed(toggle);
  }, [updateCollapsed]);

  const laneOwnerOf = useMemo(() => laneOwnerLookup(laneOwners), [laneOwners]);
  const laneOwnerOfRef = useRef(laneOwnerOf);
  laneOwnerOfRef.current = laneOwnerOf;
  // Each group's lane-order section by its primary workspace id: every read and write of the
  // server order for that group goes through it, so both viewers of a mixed-machine group use one.
  const laneScopes = useMemo(
    () => new Map(projectGroups.map((group) => [group.primaryProject.workspaceId, laneOrderScope(group, laneOwnerOf)] as const)),
    [laneOwnerOf, projectGroups],
  );
  const laneLifecycleStates = useMemo(() => {
    if (!laneLifecycles) return undefined;
    const states: Record<string, SidebarLaneLifecycle["state"]> = {};
    for (const [key, entry] of Object.entries(laneLifecycles)) {
      states[key] = entry.state;
    }
    return states;
  }, [laneLifecycles]);
  const laneLifecycleStatesRef = useRef(laneLifecycleStates);
  laneLifecycleStatesRef.current = laneLifecycleStates;
  const renderedLaneOrder = useMemo(
    () => (
      onReorderWorktrees
        ? laneOrder
        : overlayOutboxOnLaneOrder(laneOrder, standaloneOutbox, projectGroups, laneOwnerOf, laneLifecycleStates)
    ),
    [laneLifecycleStates, laneOrder, laneOwnerOf, onReorderWorktrees, projectGroups, standaloneOutbox],
  );
  const { model, rowsInput } = useSidebarModel(
    { projects, activeProjectId, worktrees, inactiveProjectWorktrees, ...(syncStatus ? { syncStatus } : {}), ...(protectedWorkspaceIds ? { protectedWorkspaceIds } : {}) },
    {
      worktreeOrder,
      ownerOrders,
      ...(accountKeyOf ? { accountKeyOf } : {}),
      collapsedGroupIds: shownCollapsed,
      ...(renderedLaneOrder ? { laneOrder: renderedLaneOrder } : {}),
      ...(laneLifecycles ? { laneLifecycles } : {}),
      ...(laneOwners ? { laneOwners } : {}),
    },
  );
  const naturalWorktreesByProject = useMemo(() => groupWorktreesByProject(rowsInput), [rowsInput]);
  // `model.worktrees` is the rendered order, so the drag list must match it or a drag lands a row
  // at an index the user did not drop it on: both use `orderRowsByHolder` with the same server
  // local-order suppression. In `renderedLaneOrder` the optimistic/outbox order overrides the
  // server's while a drag write is pending or rejected.
  const worktreesByProject = useMemo(() => {
    const result = new Map<string, Worktree[]>();
    for (const [workspaceId, rows] of naturalWorktreesByProject) {
      const scope = laneScopes.get(workspaceId) ?? { section: workspaceId, fallbackSections: [] };
      const serverCoversGroup = Boolean(
        renderedLaneOrder &&
        [scope.section, ...scope.fallbackSections].some((section) => (renderedLaneOrder[section]?.length ?? 0) > 0),
      );
      const localOrder: WorktreeOrder = serverCoversGroup ? {} : worktreeOrder;
      const localRows = applyWorktreeOrder(new Map([[workspaceId, [...rows]]]), localOrder).get(workspaceId) ?? [];
      result.set(
        workspaceId,
        orderRowsByHolder(localRows, workspaceId, dedupedProjects, ownerOrders, renderedLaneOrder, scope, laneLifecycles, accountKeyOf),
      );
    }
    return result;
  }, [accountKeyOf, dedupedProjects, laneLifecycles, laneScopes, naturalWorktreesByProject, ownerOrders, renderedLaneOrder, worktreeOrder]);

  // An owner that stores no order yet takes this desktop's, one workspace at a time: the one its hub
  // holds since the one-time import, else the local one, which is out of date after that import.
  useEffect(() => {
    const listed = (workspaceId: string) => (workspaceId === activeProjectId
      ? worktrees.length > 0
      : (inactiveProjectWorktrees?.[workspaceId]?.length ?? 0) > 0);
    const orders = localWorktreeOrderImported()
      ? Object.fromEntries(Object.entries(hubOrdersByOwner(naturalWorktreesByProject, dedupedProjects, laneOrder, laneScopes, laneLifecycles))
        .filter(([workspaceId]) => listed(workspaceId)))
      : localOrdersByOwner(worktreeOrder, naturalWorktreesByProject, dedupedProjects, listed);
    for (const [workspaceId, keys] of Object.entries(orders)) {
      void workspaceViewStore.importOrder(workspaceId, keys).catch((error: unknown) => {
        console.warn("Could not hand the worktree order to its owner:", error);
      });
    }
  }, [activeProjectId, dedupedProjects, inactiveProjectWorktrees, laneLifecycles, laneOrder, laneScopes, naturalWorktreesByProject, ownerViews, worktreeOrder, worktrees]);

  useEffect(() => {
    if (onReorderWorktrees) return;
    if (previousLaneOrder.current === laneOrder) return;
    const previous = previousLaneOrder.current;
    previousLaneOrder.current = laneOrder;
    const current = standaloneOutboxRef.current;
    const toRemove: string[] = [];
    for (const [groupId, entry] of Object.entries(current)) {
      const projected = projectOutboxEntry(entry, projectGroups, laneOwnerOf, laneLifecycleStates);
      const sectionId = projected.sectionId;
      const incomingSig = laneOrder?.[sectionId]?.join("\u0000") ?? "";
      const prevSig = previous?.[sectionId]?.join("\u0000") ?? "";
      const synced = standaloneSyncedBase.current.get(groupId);
      if (synced && synced.writeId === entry.writeId) {
        if (incomingSig !== synced.baseSignature && laneOrder?.[sectionId] !== undefined) {
          standaloneSyncedBase.current.delete(groupId);
          toRemove.push(groupId);
        }
        continue;
      }
      if (standaloneWrites.current.has(groupId)) continue;
      if (entry.status === "rejected" && laneOrder?.[sectionId] !== undefined) {
        toRemove.push(groupId);
        continue;
      }
      if (entry.status === "pending" && incomingSig !== prevSig && laneOrder?.[sectionId] !== undefined) {
        toRemove.push(groupId);
      }
    }
    if (toRemove.length > 0) {
      setStandaloneOutbox((existing) => {
        const next = { ...existing };
        for (const groupId of toRemove) delete next[groupId];
        standaloneOutboxRef.current = next;
        return next;
      });
    }
  }, [laneLifecycleStates, laneOrder, laneOwnerOf, onReorderWorktrees, projectGroups]);
  const projectById = useMemo(() => new Map(projects.map((project) => [project.workspaceId, project])), [projects]);
  const groupById = useMemo(() => new Map(projectGroups.map((group) => [group.groupId, group])), [projectGroups]);
  // `selectableByKey` is what a selection hands the app: the row stamped with the project whose
  // list shows it, so a row with no workspace of its own is never re-attributed by path.
  const { worktreeByKey, selectableByKey } = useMemo(() => {
    const rows = new Map<string, Worktree>();
    const selectable = new Map<string, Worktree>();
    for (const group of projectGroups) {
      for (const row of worktreesByProject.get(group.primaryProject.workspaceId) ?? []) {
        const key = worktreeSortableId(group.groupId, row.path, row.workspaceId);
        rows.set(key, row);
        selectable.set(key, ownedWorktreeRow(row, group.groupId));
      }
    }
    return { worktreeByKey: rows, selectableByKey: selectable };
  }, [projectGroups, worktreesByProject]);
  const agentsByPath = useMemo(() => agentsByWorktreePath(agents), [agents]);

  // The filter is session-only UI state: never persisted.
  const [filterQuery, setFilterQuery] = useState("");
  const [uncontrolledOpenMachines, setUncontrolledOpenMachines] = useState<ReadonlySet<string>>(() => new Set());
  const openMachines = controlledOpenMachines ?? uncontrolledOpenMachines;
  const handleOpenMachinesChange = useCallback((next: ReadonlySet<string>) => {
    if (controlledOpenMachines === undefined) setUncontrolledOpenMachines(next);
    onOpenMachinesChange?.(next);
  }, [controlledOpenMachines, onOpenMachinesChange]);
  const onShortcutViewChangeRef = useRef(onShortcutViewChange);
  onShortcutViewChangeRef.current = onShortcutViewChange;
  useLayoutEffect(() => {
    if (!open || sidebarView !== "worktrees") {
      onShortcutViewChangeRef.current?.(null);
      return;
    }
    onShortcutViewChangeRef.current?.({
      collapsedGroupIds: shownCollapsed,
      showWorktrees: model.showWorktrees !== false,
      openMachines,
      filterQuery,
      worktreeOrder,
      ...(renderedLaneOrder ? { laneOrder: renderedLaneOrder } : {}),
    });
  }, [filterQuery, model.showWorktrees, open, openMachines, renderedLaneOrder, shownCollapsed, sidebarView, worktreeOrder]);
  useLayoutEffect(() => () => {
    onShortcutViewChangeRef.current?.(null);
  }, []);
  const startupSettled = useStartupSettled().settled;
  const { snapshot: supervisorSnapshot, now: supervisorNow } = useSettledSupervisor(startupSettled);

  // Hover preload warms a parked workspace's restore data only (no PTY, no native surface), and
  // only after startup settled. A workspace with a live parked snapshot already has fresher state.
  const preloadTimers = useRef(new Map<string, ReturnType<typeof setTimeout>>());
  useEffect(() => {
    const timers = preloadTimers.current;
    return () => {
      for (const timer of timers.values()) clearTimeout(timer);
      timers.clear();
    };
  }, []);
  const hoverPreloadByWorkspace = useMemo(() => {
    const byWorkspace = new Map<string, WorktreeRowHoverPreloadProps>();
    if (!startupSettled) return byWorkspace;
    for (const project of projects) {
      const workspaceId = project.workspaceId;
      if (workspaceId === activeProjectId) continue;
      byWorkspace.set(workspaceId, {
        onHoverStart: () => {
          if (preloadTimers.current.has(workspaceId) || getWorkspaceSnapshot(workspaceId)) return;
          preloadTimers.current.set(workspaceId, setTimeout(() => {
            preloadTimers.current.delete(workspaceId);
            void preloadWorkspaceSnapshots([workspaceId]).catch((error: unknown) => {
              console.warn("Sidebar hover preload skipped:", error);
            });
          }, SIDEBAR_HOVER_PRELOAD_DELAY_MS));
        },
        onHoverEnd: () => {
          const timer = preloadTimers.current.get(workspaceId);
          if (timer === undefined) return;
          clearTimeout(timer);
          preloadTimers.current.delete(workspaceId);
        },
      });
    }
    return byWorkspace;
  }, [activeProjectId, projects, startupSettled]);
  const typingPathsKey = useMemo(() => [...new Set(model.projects.flatMap((project) =>
    project.worktrees.filter((row) => supervisorTypingIn(supervisorSnapshot, supervisorNow, row.path)).map((row) => row.path),
  ))].sort().join("\u0000"), [model, supervisorSnapshot, supervisorNow]);
  const typingPaths = useMemo(() => new Set(typingPathsKey ? typingPathsKey.split("\u0000") : []), [typingPathsKey]);
  const live = useMemo(() => sidebarLiveState(model, {
    activityByWorktreePath,
    activityByWorktreeKey,
    // The same reduced signals the publisher sends to the remote (its activity overrides the raw map).
    ...sidebarSessionSignals(model, { activityByWorktreePath, activityByWorktreeKey, unreadWorktreePaths, unreadWorktreeKeys: ownerUnreadKeys, agentStateByPath: agentStatesByPath(agentsByPath) }),
    activeWorkspaceId: activeProjectId,
    activePath,
    isSupervisorTyping: (path) => typingPaths.has(path),
  }, filterQuery), [activePath, activeProjectId, activityByWorktreeKey, activityByWorktreePath, agentsByPath, filterQuery, model, typingPaths, unreadWorktreePaths, ownerUnreadKeys]);
  const canCreateWorktree = (project: RegisteredProject) => project.gitRoot !== null && project.target?.kind !== "ssh";

  const projectChrome = (node: SidebarProjectNode) => {
    const project = projectById.get(node.primaryWorkspaceId);
    if (!project) return {};
    const remote = project.target && project.target.kind !== "local" ? project.target : null;
    const slot = live.projects[node.groupId] ?? { kind: "none" as const };
    const pairedHostId = remote?.kind === "pairedDaemon" ? remote.hostId : null;
    const onActivateSlot = slot.kind === "paired" && !slot.connected && pairedHostId && onOpenSettings
      ? () => onOpenSettings("remote", {
          page: "machines",
          filter: "all",
          machine: { kind: "pairedDaemon", hostId: pairedHostId, generation: remoteState.hosts[pairedHostId]?.generation ?? "" },
        })
      : undefined;
    const isLocal = !isRemoteWorkspaceId(project.workspaceId) && !isPairedWorkspaceId(project.workspaceId);
    const showMenu = (position: { x: number; y: number }) => {
      menuAbortRef.current?.abort();
      const controller = new AbortController();
      menuAbortRef.current = controller;
      openProjectMenu(project, position, {
        onCreateWorktree: () => onCreateWorktree(project),
        onManageDisk: onManageDisk ? () => onManageDisk(project) : undefined,
        onOpenHistory: onOpenHistory && isLocal ? () => onOpenHistory(project) : undefined,
        onRemoveProject: onRemoveProject ? () => onRemoveProject(project) : undefined,
        workspaceActions: isLocal ? workspaceActionsByProject?.[project.workspaceId] : undefined,
        onRunWorkspaceAction:
          isLocal && onRunWorkspaceAction
            ? (action) => onRunWorkspaceAction(project, action)
            : undefined,
      }, controller.signal);
    };
    return {
      title: remote ? `SSH: ${node.hostLabel} - ${project.repoRoot}` : project.repoRoot,
      addWorktreeLabel: `Add worktree to ${project.workspaceId}`,
      onAddWorktree: project.gitRoot !== null ? () => onCreateWorktree(project) : undefined,
      onMoreActions: (event: MouseEvent<HTMLButtonElement>) => {
        event.stopPropagation();
        const rect = event.currentTarget.getBoundingClientRect();
        showMenu({ x: rect.left, y: rect.bottom });
      },
      onContextMenu: (event: MouseEvent) => {
        event.preventDefault();
        event.stopPropagation();
        showMenu({ x: event.clientX, y: event.clientY });
      },
      onActivateSlot,
      slotAriaLabel: onActivateSlot ? `${slot.kind === "none" ? "" : slot.label}: open remote settings for ${node.hostLabel ?? node.label}` : undefined,
      onCreateWorktree: canCreateWorktree(project) ? () => onCreateWorktree(project) : undefined,
    };
  };

  const handleRowResetAgentState = useCallback(
    async (targetWorktree: Worktree, projectWorkspaceId: string) => {
      const targetWorkspaceId = targetWorktree.workspaceId || projectWorkspaceId;
      if (!targetWorkspaceId || targetWorkspaceId === activeProjectId) {
        onResetAgentState?.(targetWorktree);
        return;
      }
      const snapshot = getWorkspaceSnapshot(targetWorkspaceId);
      const matchingSessions = snapshot
        ? Object.values(snapshot.sessions).filter((session) =>
            isSameWorktreePath(session.worktreePath ?? session.cwd ?? "", targetWorktree.path),
          )
        : [];
      if (matchingSessions.length === 0) {
        toast.info("No active agent session for this row");
        return;
      }
      const results = await Promise.allSettled(
        matchingSessions.map(async (session) => {
          const backendId = session.backendSessionId || session.id;
          await resetAgentState(backendId);
          return session.id;
        }),
      );
      const succeededIds = results
        .filter((result): result is PromiseFulfilledResult<string> => result.status === "fulfilled")
        .map((result) => result.value);
      if (snapshot && succeededIds.length > 0) {
        const nextActivity = snapshot.activityBySessionId ? { ...snapshot.activityBySessionId } : undefined;
        const nextEpisodes = snapshot.attentionEpisodeAtBySession ? { ...snapshot.attentionEpisodeAtBySession } : undefined;
        for (const id of succeededIds) {
          if (nextActivity) delete nextActivity[id];
          if (nextEpisodes) delete nextEpisodes[id];
        }
        setWorkspaceSnapshot(targetWorkspaceId, {
          ...snapshot,
          ...(nextActivity ? { activityBySessionId: nextActivity } : {}),
          ...(nextEpisodes ? { attentionEpisodeAtBySession: nextEpisodes } : {}),
        });
      }
      const failures = results.filter((result): result is PromiseRejectedResult => result.status === "rejected");
      if (failures.length > 0) {
        toastError(
          failures[0].reason,
          `Couldn't reset agent state for ${failures.length} of ${matchingSessions.length} sessions.`,
        );
      } else {
        toast.success("Agent state reset");
      }
    },
    [activeProjectId, onResetAgentState],
  );

  const renderRow = (node: SidebarProjectNode, row: SidebarWorktreeNode, rowLive: SidebarRowLive) => {
    const project = projectById.get(node.primaryWorkspaceId);
    const group = groupById.get(node.groupId);
    if (!project || !group) return null;
    if (isStandaloneRemoteGroup(group)) {
      const root = { ...projectRootWorktree(project, node.hostLabel ?? undefined), hostPlatform: row.hostPlatform ?? null, hostConnectivity: row.hostConnectivity ?? null };
      return (
        <div role="listitem">
          <SidebarWorktreeRow
            node={row}
            live={rowLive}
            hoverDetail={worktreeUnavailableReason(root) ?? row.path}
            shortcutWorkspaceId={project.workspaceId}
            onSelect={() => onSelectWorktree(root)}
          />
        </div>
      );
    }
    const worktree = worktreeByKey.get(row.key);
    if (!worktree) return null;
    const hoverPreloadProps = hoverPreloadByWorkspace.get(worktree.workspaceId ?? project.workspaceId);
    const blockMode = model.showWorktrees === false && filterQuery.trim() === "";
    const blockTier = blockMode ? machineBlockTiersByKey(node.worktrees).get(row.machineKey ?? "") : undefined;
    return (
      <SortableWorktreeRow
        workspaceId={node.groupId}
        lifecycleTier={worktreeLifecycleTier(row.lifecycle)}
        {...(row.machineKey !== undefined ? { machineKey: row.machineKey } : {})}
        {...(blockTier ? { blockTier } : {})}
        blockMode={blockMode}
        {...(hoverPreloadProps ? { hoverPreloadProps } : {})}
        {...worktreeListRowProps(worktree, {
          repoRoot: project.repoRoot,
          activePath: rowLive.active ? activePath : "",
          activeWorkspaceId: activeProjectId,
          statuses,
          unreadWorktreePaths,
          activityByWorktreePath,
          onSelect: onSelectWorktree,
          onCreateWorktree: canCreateWorktree(project) ? () => onCreateWorktree(project) : undefined,
          onDelete: onDeleteWorktree,
          ...(onResetAgentState
            ? { onResetAgentState: (target: Worktree) => void handleRowResetAgentState(target, node.groupId) }
            : {}),
          onOpenCheckpoints: (target: Worktree) => {
            const identity = worktreeIdentity(target);
            const wsId = target.workspaceId ?? project.workspaceId;
            if (!identity || !wsId || isRemoteWorkspaceId(wsId) || isPairedWorkspaceId(wsId)) return;
            setCheckpointsTarget({ workspaceId: wsId, worktree: identity, label: worktreeLabel(target) });
          },
          sortableWorkspaceId: node.groupId,
          agentsByPath,
          laneState: row.lifecycle,
          ...(onLaneAction ? { onLaneAction } : {}),
        })}
        live={rowLive}
      />
    );
  };

  const reorder: SidebarReorder = {
    projects: (children) => (
      <SortableContext items={model.projects.map((node) => projectSortableId(node.groupId))} strategy={verticalListSortingStrategy}>
        {children}
      </SortableContext>
    ),
    section: (node, header, body) => (
      <SortableProjectSection workspaceId={node.groupId} header={header}>{body}</SortableProjectSection>
    ),
    rows: (_node, rows, children) => (
      <SortableContext items={rows.map((row) => row.key)} strategy={verticalListSortingStrategy}>{children}</SortableContext>
    ),
  };

  const endResize = useCallback(() => {
    if (!dragRef.current) return;
    dragRef.current = null;
    saveWidth(widthRef.current);
    document.body.style.cursor = "";
    setResizing(false);
  }, [saveWidth]);

  useEffect(() => {
    const handlePointerMove = (event: PointerEvent) => {
      const drag = dragRef.current;
      if (!drag) return;
      const nextWidth = clampSidebarWidth(drag.startWidth + event.clientX - drag.startX, widthRange);
      widthRef.current = nextWidth;
      setWidth(nextWidth);
    };
    window.addEventListener("pointermove", handlePointerMove);
    window.addEventListener("pointerup", endResize);
    window.addEventListener("pointercancel", endResize);
    return () => {
      window.removeEventListener("pointermove", handlePointerMove);
      window.removeEventListener("pointerup", endResize);
      window.removeEventListener("pointercancel", endResize);
      document.body.style.cursor = "";
    };
  }, [endResize, widthRange]);

  const startResize = (event: React.PointerEvent<HTMLDivElement>) => {
    event.preventDefault();
    event.stopPropagation();
    dragRef.current = { startX: event.clientX, startWidth: widthRef.current };
    document.body.style.cursor = "col-resize";
    setResizing(true);
    // Capturing the pointer keeps pointerup/lostpointercapture routed here even over a native pane.
    try {
      event.currentTarget.setPointerCapture?.(event.pointerId);
    } catch {
      // The pointer may already be released; window listeners still end the drag.
    }
  };

  const resizeWithKeyboard = (event: React.KeyboardEvent<HTMLDivElement>) => {
    if (event.key !== "ArrowLeft" && event.key !== "ArrowRight") return;
    event.preventDefault();
    const delta = event.key === "ArrowLeft" ? -SIDEBAR_KEYBOARD_STEP : SIDEBAR_KEYBOARD_STEP;
    const nextWidth = clampSidebarWidth(widthRef.current + delta, widthRange);
    widthRef.current = nextWidth;
    setWidth(nextWidth);
    saveWidth(nextWidth);
  };

  const handleDragStart = (event: DragStartEvent) => {
    const data = readSidebarDragData(event.active.data.current);
    if (data) setActiveDrag(data);
  };

  /**
   * A row dropped on another machine's row moves its whole machine there, in the account document's
   * project order. The group keeps its place in the list. Returns the notice of a refusal.
   */
  const moveMachine = (machines: readonly { workspaceId: string; key: string }[], from: string, to: string): string | null => {
    const view = accountCollapse.view;
    const listed = view?.sync.getSnapshot().document?.projects.map((project) => project.key) ?? [];
    const members = machines.filter((machine) => listed.includes(machine.key));
    const fromIndex = members.findIndex((machine) => machine.workspaceId === from);
    const toIndex = members.findIndex((machine) => machine.workspaceId === to);
    if (!view || fromIndex < 0 || toIndex < 0) {
      return "This machine's place is not saved in your account, so it cannot be moved.";
    }
    const moved = arrayMove(members, fromIndex, toIndex).map((machine) => machine.key);
    return view.apply({ type: "reorderWithin", keys: moved })
      ? null
      : "Could not save worktree order.";
  };

  const handleDragEnd = (event: DragEndEvent) => {
    const active = readSidebarDragData(event.active.data.current);
    const over = readSidebarDragData(event.over?.data.current);
    setActiveDrag(null);
    if (active?.type === "sidebar-worktree" && !onReorderWorktrees) {
      const prunedOrder = pruneWorktreeOrder(worktreeOrderRef.current, naturalWorktreesByProject);
      if (!worktreeOrdersEqual(prunedOrder, worktreeOrderRef.current)) {
        worktreeOrderRef.current = prunedOrder;
        setStandaloneWorktreeOrder(prunedOrder);
      }
      persistWorktreeOrder(prunedOrder);
    }
    if (!active || !over || active.type !== over.type) return;

    if (active.type === "sidebar-project" && over.type === "sidebar-project") {
      // A project row is a whole group, so the order sent is the groups' ids in their new order:
      // moving only the group's head row leaves the group wherever another member sits first.
      const groupIds = projectGroups.map((group) => group.groupId);
      const fromIndex = groupIds.indexOf(active.workspaceId);
      const toIndex = groupIds.indexOf(over.workspaceId);
      if (fromIndex < 0 || toIndex < 0 || fromIndex === toIndex) return;
      onReorderProjects(arrayMove(groupIds, fromIndex, toIndex));
      return;
    }

    if (active.type !== "sidebar-worktree" || over.type !== "sidebar-worktree") {
      return;
    }

    // Resolve both drag endpoints against the current model first so a mid-drag primary project
    // shift does not silently drop a valid within-group reorder.
    const resolved = resolveDragTargetGroup(model.projects, active, over);
    if (!resolved) return;

    const groupId = resolved.project.groupId;
    const rows = worktreesByProject.get(groupId) ?? [];
    const activeRow = worktreeByKey.get(resolved.activeNode.key);
    const overRow = worktreeByKey.get(resolved.overNode.key);
    const movedWorkspaceId = activeRow?.workspaceId ?? resolved.activeNode.workspaceId ?? groupId;
    const overWorkspaceId = overRow?.workspaceId ?? resolved.overNode.workspaceId ?? groupId;
    const machines = accountMachines(rows, groupId, dedupedProjects, accountKeyOf);
    if (machines && movedWorkspaceId !== overWorkspaceId) {
      const refusal = moveMachine(machines, movedWorkspaceId, overWorkspaceId);
      setMoveMachineError(refusal);
      if (!refusal) workspaceViewStore.clearRefusedOrder();
      return;
    }

    const mode = model.showWorktrees === false && filterQuery.trim() === "" ? "machineBlocks" : "flat";
    const reorderedNodes = computeWorktreeReorder({
      nodes: resolved.project.worktrees,
      activeKey: resolved.activeNode.key,
      overKey: resolved.overNode.key,
      mode,
    });
    if (!reorderedNodes) return;

    setMoveMachineError(null);
    const sectionId = laneScopes.get(groupId)?.section ?? groupId;
    const sortableIds = reorderedNodes.map((node) => node.key);
    const liveNodes = reorderedNodes.filter((node) => node.lifecycle !== "archived");
    const nextRows = reorderedNodes
      .map((node) => worktreeByKey.get(node.key))
      .filter((wt): wt is Worktree => wt !== undefined);
    const intentRows = liveNodes.map((node) => {
      const wt = worktreeByKey.get(node.key);
      return {
        worktreePath: node.path,
        rowWorkspaceId: wt?.workspaceId ?? node.workspaceId,
        worktreeSlug: node.worktreeSlug,
        branch: wt?.branch ?? null,
        fallbackKey: node.lifecycleKey,
      };
    });
    const keys = [...new Set(liveNodes.map((node) => node.lifecycleKey))];
    const intent: WorktreeReorderIntent = { groupId, sectionId, rows: intentRows, keys, sortableIds };

    // Each member workspace's owner takes its own rows' new order.
    const ownerKeysOf = (ordered: readonly Worktree[]) => ordered
      .filter((row) => (row.workspaceId ?? groupId) === movedWorkspaceId)
      .map((row) => ownerRowKey(row, dedupedProjects.find((project) => project.workspaceId === movedWorkspaceId)?.repoRoot));
    // Pins move rows on this desktop only, so they say nothing about the order the owner has.
    const unpinned = rows.filter((row) => !isPinnedLane(laneLifecycles?.[worktreeLifecycleKey(row, groupId, laneOwnerOf)]));
    void workspaceViewStore.reorder(movedWorkspaceId, ownerKeysOf(nextRows), ownerKeysOf(unpinned)).catch((error: unknown) => {
      console.error("The owner refused the worktree order.", error);
    });

    // An order has one holder. The hub gets it when the owner keeps none; beside the owner it
    // only places the rows of a group's machines among each other, unless the account does.
    const ownerKeeps = ownerViews[movedWorkspaceId] !== undefined
      && (machines !== null || rows.every((row) => (row.workspaceId ?? groupId) === movedWorkspaceId));

    if (ownerKeeps) {
      if (!localWorktreeOrderImported()) {
        const nextOrder = pruneWorktreeOrder(
          { ...worktreeOrderRef.current, [groupId]: sortableIds },
          naturalWorktreesByProject,
        );
        worktreeOrderRef.current = nextOrder;
        setStandaloneWorktreeOrder(nextOrder);
        persistWorktreeOrder(nextOrder);
      }
      return;
    }

    if (onReorderWorktrees) {
      onReorderWorktrees(intent);
      return;
    }

    // Standalone `<Sidebar>` path (tests/harnesses mounted without `onReorderWorktrees`):
    const nextOrder = pruneWorktreeOrder(
      { ...worktreeOrderRef.current, [groupId]: sortableIds },
      naturalWorktreesByProject,
    );
    worktreeOrderRef.current = nextOrder;
    setStandaloneWorktreeOrder(nextOrder);

    const transport = declaredLaneLifecycleTransport();
    if (!transport) {
      persistWorktreeOrder(nextOrder);
      return;
    }
    if (!localWorktreeOrderImported()) {
      persistWorktreeOrder(nextOrder);
    }
    const entry = createOutboxEntry(intent, "pending");
    const updateStandalone = (updater: (current: Record<string, PendingWorktreeOrderEntry>) => Record<string, PendingWorktreeOrderEntry>) => {
      setStandaloneOutbox((current) => {
        const next = updater(current);
        standaloneOutboxRef.current = next;
        return next;
      });
    };
    const nextStandalone = { ...standaloneOutboxRef.current, [groupId]: entry };
    standaloneOutboxRef.current = nextStandalone;
    setStandaloneOutbox(nextStandalone);

    const writeOrder = async () => {
      const latest = standaloneOutboxRef.current[groupId];
      if (!latest || latest.writeId !== entry.writeId) return;
      if (!localWorktreeOrderImported()) {
        await importLocalWorktreeOrderOnce(transport);
      }
      const projected = projectOutboxEntry(
        latest,
        projectGroupsRef.current,
        laneOwnerOfRef.current,
        laneLifecycleStatesRef.current,
      );
      if (projected.keys.length === 0) {
        updateStandalone((current) => {
          if (current[groupId]?.writeId !== entry.writeId) return current;
          const { [groupId]: _removed, ...rest } = current;
          return rest;
        });
        return;
      }
      const signatureBeforeWrite = laneOrderRef.current?.[projected.sectionId]?.join("\u0000") ?? "";
      const returnedModel = await persistLaneOrder(projected.sectionId, projected.keys, transport);
      if (standaloneOutboxRef.current[groupId]?.writeId !== entry.writeId) return;
      const expectedSig = projected.keys.join("\u0000");
      if (!onRefreshLaneOrder) {
        if (returnedModel) {
          standaloneSyncedBase.current.set(groupId, { writeId: entry.writeId, sectionId: projected.sectionId, baseSignature: signatureBeforeWrite });
        }
        return;
      }
      await onRefreshLaneOrder();
      if (standaloneOutboxRef.current[groupId]?.writeId !== entry.writeId) return;
      const currentSig = laneOrderRef.current?.[projected.sectionId]?.join("\u0000") ?? "";
      if (
        (currentSig !== signatureBeforeWrite || currentSig === expectedSig) &&
        laneOrderRef.current?.[projected.sectionId] !== undefined
      ) {
        standaloneSyncedBase.current.delete(groupId);
        updateStandalone((current) => {
          if (current[groupId]?.writeId !== entry.writeId) return current;
          const { [groupId]: _removed, ...rest } = current;
          return rest;
        });
      } else {
        standaloneSyncedBase.current.set(groupId, { writeId: entry.writeId, sectionId: projected.sectionId, baseSignature: signatureBeforeWrite });
      }
    };

    const previousWrite = standaloneWrites.current.get(groupId);
    const write = previousWrite
      ? previousWrite.catch(() => undefined).then(writeOrder)
      : writeOrder();
    standaloneWrites.current.set(groupId, write);
    void write.catch((error: unknown) => {
      if (standaloneOutboxRef.current[groupId]?.writeId !== entry.writeId) return;
      const kind = classifyWorktreeOrderError(error);
      const message = error instanceof Error ? error.message : String(error);
      if (kind === "unsupported") {
        persistWorktreeOrderFallback(nextOrder);
        updateStandalone((current) => {
          if (current[groupId]?.writeId !== entry.writeId) return current;
          const { [groupId]: _removed, ...rest } = current;
          return rest;
        });
      } else {
        console.error("Lane order write failed; keeping the dragged order visible.", error);
        updateStandalone((current) => {
          const existing = current[groupId];
          if (!existing || existing.writeId !== entry.writeId) return current;
          return { ...current, [groupId]: { ...existing, status: kind, lastError: message } };
        });
      }
    }).finally(() => {
      if (standaloneWrites.current.get(groupId) === write) standaloneWrites.current.delete(groupId);
    });
  };

  const activeProjectOverlay =
    activeDrag?.type === "sidebar-project" ? projectById.get(activeDrag.workspaceId) : undefined;
  const activeWorktreeOverlay =
    activeDrag?.type === "sidebar-worktree"
      ? worktreesByProject
          .get(activeDrag.workspaceId)
          ?.find((worktree) => worktreeSortableId(activeDrag.workspaceId, worktree.path, worktree.workspaceId) ===
            worktreeSortableId(activeDrag.workspaceId, activeDrag.worktreePath, activeDrag.rowWorkspaceId))
      : undefined;

  if (!open) {
    return null;
  }

  const hide = onToggle ?? onHide;
  const showRailControls = !hideRailControls;
  return (
    <SidebarHoverCardProvider>
    <DndContext
      sensors={sensors}
      collisionDetection={sidebarCollisionDetection}
      onDragStart={handleDragStart}
      onDragEnd={handleDragEnd}
      onDragCancel={() => setActiveDrag(null)}
    >
      <SidebarHoverCardDndMonitor />
      <aside
        data-sidebar-boundary="true"
        data-slot="sidebar"
        data-app-sidebar=""
        className="relative flex h-full shrink-0 flex-col overflow-hidden bg-worktree-sidebar text-worktree-sidebar-foreground"
        style={{ width: `${width}px`, minWidth: `${widthRange.min}px`, maxWidth: `${widthRange.max}px` }}
      >
        {(laneOrderError || refusedOrder || unsentOrder) ? (
          <ErrorNote
            error={
              laneOrderError ??
              (refusedOrder
                ? "Could not save worktree order."
                : "Could not save worktree order. The displayed order is temporary.")
            }
            className="px-3 py-2"
          />
        ) : null}
        <SidebarView
          model={model}
          live={live}
          activeWorkspaceId={activeProjectId}
          actions={{
            selectWorktree: (_node, row) => {
              const worktree = selectableByKey.get(row.key);
              if (worktree) onSelectWorktree(worktree);
            },
            toggleGroup: toggleProject,
            addProject: onAddProject,
            hideSidebar: showRailControls && hide ? hide : undefined,
            openSettings: showRailControls && onOpenSettings ? () => onOpenSettings() : undefined,
            openResources: showRailControls && onOpenResources ? onOpenResources : undefined,
            // The desktop rail is the view switch there; standalone keeps the in-sidebar tabs.
            onViewChange: panelMode && !hideViewTabs ? setChosenView : undefined,
            openInbox: () => setInboxOpen((open) => !open),
            inboxCount,
          }}
          filter={{ query: filterQuery, onChange: setFilterQuery }}
          view={sidebarView}
          supervisor={onFocusSupervisorSession ? { content: <SupervisorBotHost onFocusSession={onFocusSupervisorSession} workspaceId={activeProjectId ?? null} registeredWorkspaceId={registeredProjectId} /> } : undefined}
          titlebarLeading={(() => {
            const clearance = trafficLightClearancePx ?? (isMac ? 72 : 0);
            if (clearance <= 0) return null;
            return (
              <div
                data-testid={trafficLightClearancePx !== undefined ? "sidebar-traffic-light-overhang-pad" : "titlebar-traffic-light-pad"}
                className="shrink-0"
                style={{ width: `${clearance}px` }}
                aria-hidden="true"
              />
            );
          })()}
          titlebarProps={{ "data-testid": "sidebar-drag-region", "data-tauri-drag-region": true }}
          contextChip={contextChip}
          inboxOpen={inboxOpen}
          shortcuts={{
            hideSidebar: showRailControls && hide ? "sidebar.left.toggle" : undefined,
            addProject: "project.add",
            settings: showRailControls && onOpenSettings ? "settings.toggle" : undefined,
          }}
          projectChrome={projectChrome}
          renderRow={renderRow}
          reorder={reorder}
          openMachines={openMachines}
          onOpenMachinesChange={handleOpenMachinesChange}
        />

        {footerSlot}

        {inboxOpen ? (
          <InboxPopover onClose={() => setInboxOpen(false)} onFocusSession={onFocusSupervisorSession ?? noop}
            items={inboxItems} onFocusItem={onFocusInboxItem}
            onAcknowledgeItem={onAcknowledgeInboxItem} onAcknowledgeAll={onAcknowledgeAllInbox} />
        ) : null}

        {checkpointsTarget ? (
          <WorktreeCheckpointsPopover
            workspaceId={checkpointsTarget.workspaceId}
            worktree={checkpointsTarget.worktree}
            worktreeLabel={checkpointsTarget.label}
            onClose={() => setCheckpointsTarget(null)}
          />
        ) : null}

        <div
          role="separator"
          aria-label="Resize sidebar"
          aria-orientation="vertical"
          aria-valuemin={widthRange.min}
          aria-valuemax={widthRange.max}
          aria-valuenow={width}
          tabIndex={0}
          onPointerDown={startResize}
          onLostPointerCapture={endResize}
          onKeyDown={resizeWithKeyboard}
          className="group no-drag absolute inset-y-0 right-0 z-30 w-1.5 cursor-col-resize touch-none"
        >
          <span className="pointer-events-none absolute inset-y-0 right-0 w-px bg-worktree-sidebar-border transition-colors group-hover:bg-ring/45" />
        </div>
        {resizing ? (
          // The mask swallows the pointerup so a native pane under the cursor cannot eat it and
          // leave the drag (and the full-screen mask) stuck forever. It is aria-hidden because it
          // is not a real dialog, so it opts in explicitly: hidden surfaces no longer suppress
          // pane input, but this one must keep making native surfaces yield.
          <div
            role="dialog"
            aria-hidden="true"
            data-native-terminal-force-yield="true"
            data-testid="sidebar-resize-mask"
            className="fixed inset-0 z-50 cursor-col-resize"
          />
        ) : null}
        {activeDrag ? (
          // Forces native terminal and browser child views to yield during sidebar drags so
          // drifting past the sidebar edge cannot lose pointermove or pointerup.
          <div
            role="dialog"
            aria-hidden="true"
            data-native-terminal-force-yield="true"
            data-testid="sidebar-dnd-mask"
            className="pointer-events-none fixed inset-0 z-40"
          />
        ) : null}
      </aside>

      <DragOverlay dropAnimation={null}>
        {activeProjectOverlay ? (
          <div data-testid="sidebar-drag-overlay" className="w-sidebar max-w-[calc(100vw-1rem)]">
            <SidebarDragRow kind="project" overlay>
              <SidebarProjectHeader
                label={projectDisplayLabel(activeProjectOverlay, projectHostLabel(activeProjectOverlay, { hosts, remoteState }), true)}
                active={activeProjectOverlay.workspaceId === activeProjectId}
                expanded={!shownCollapsed.has(activeProjectOverlay.workspaceId)}
                slot={live.projects[activeProjectOverlay.workspaceId] ?? { kind: "none" }}
                onAddWorktree={activeProjectOverlay.gitRoot !== null ? noop : undefined}
                addWorktreeLabel={`Add worktree to ${activeProjectOverlay.workspaceId}`}
                onMoreActions={noop}
                inert
              />
            </SidebarDragRow>
          </div>
        ) : activeWorktreeOverlay && activeDrag?.type === "sidebar-worktree" ? (
          <div data-testid="sidebar-drag-overlay" className="w-sidebar max-w-[calc(100vw-1rem)]">
            <SidebarDragRow kind="worktree" overlay>
              <WorktreeRow
                hoverCardDisabled
                worktree={activeWorktreeOverlay}
                repoRoot={projectById.get(activeDrag.workspaceId)?.repoRoot}
                active={live.rows[worktreeSortableId(activeDrag.workspaceId, activeWorktreeOverlay.path, activeWorktreeOverlay.workspaceId)]?.active ?? false}
                agent={agents.find((agent) => agent.worktreePath === activeWorktreeOverlay.path)}
                status={statuses[activeWorktreeOverlay.path]}
                unread={Boolean(unreadWorktreePaths?.[activeWorktreeOverlay.path] || activityByWorktreePath?.[activeWorktreeOverlay.path]?.hasUnread
                  || ownerUnreadKeys[worktreeActivityKey(activeWorktreeOverlay.workspaceId ?? activeDrag.workspaceId, activeWorktreeOverlay.path)])}
                activitySummary={activityByWorktreePath?.[activeWorktreeOverlay.path]}
                onSelect={noop}
                onDelete={noop}
              />
            </SidebarDragRow>
          </div>
        ) : null}
      </DragOverlay>
    </DndContext>
    </SidebarHoverCardProvider>
  );
}
