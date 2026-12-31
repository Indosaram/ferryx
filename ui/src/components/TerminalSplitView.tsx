import {
  DndContext,
  DragOverlay,
  KeyboardSensor,
  PointerSensor,
  pointerWithin,
  useDraggable,
  useDroppable,
  useSensor,
  useSensors,
  type CollisionDetection,
  type Modifier,
  type DragCancelEvent,
  type DragEndEvent,
  type DragOverEvent,
  type DragStartEvent,
  type UniqueIdentifier,
} from "@dnd-kit/core";
import { sortableKeyboardCoordinates } from "@dnd-kit/sortable";
import { getEventCoordinates } from "@dnd-kit/utilities";
import { Bot, Columns2, Command, Copy, Globe, Mail, Maximize2, MessageSquare, Minimize2, Monitor, Radio, RotateCcw, Rows2, SquareTerminal, X } from "lucide-react";
import { continuationOutcomeUnknown, continuationUnknownHeld } from "../lib/agentResume";
import { getContinuationAffordance } from "../lib/agentResumeAffordance";
import type { AgentContinueMode, SpawnTerminalRequest } from "../lib/tauri";
import { ContinueInNewPaneButtons } from "./ContinueInNewPaneButtons";
import React, { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { clearPaneFlash, usePaneFlashToken } from "../lib/paneFlash";

import type { ActivitySummary, TerminalActivity, TerminalActivityState } from "../lib/activity";
import type { BrowserReloadOptions } from "../lib/browserTauri";
import type {
  BrowserTab,
  LayoutState,
  PaneContent,
  TabGroup,
  TabGroupLayoutNode,
  TabPaneLayout,
  TerminalSession,
  WorkspaceTab,
} from "../lib/types";
import { isTerminalTab } from "../lib/types";
import { defaultContentForTab, focusedPaneSessionId, getTabPaneLayout, normalizeLayout, toPaneContent } from "../state/layout";
import { paneBroadcastStore, usePaneBroadcastSelection } from "../state/paneBroadcast";
import { computeTerminalTabDisplay, type TerminalTabDisplay } from "../state/tabDisplay";
import { isPairedWorkspaceId, isRemoteWorkspaceId } from "../lib/remoteProject";
import {
  openForwardedUrlInSplitBrowser,
  remoteLocalhostForwardStore,
  stopAndClearRemoteLocalhostForward,
  usePaneLocalhostForwards,
} from "../lib/remoteLocalhostForward";
import { RemoteLocalhostForwardChips } from "./RemoteLocalhostForwardChip";
import { isOpenElsewhere, paneHolder } from "../lib/recoveryReasonCopy";
import { isLaunchableChatAgent } from "../lib/chatLaunchTypes";
import { toast } from "./ui/sonner";
import { accountProviderOf, useAgentAccountProfiles, type AgentAccountProfile } from "../lib/agentAccounts";
import { chatBindingNotice, chatBindingOf, isStandbyBackendSessionId, type ChatBinding } from "../lib/sessionLifecycle";
import { formatPaneDebugInfo } from "../lib/paneDebugInfo";
import { copyTextToClipboard } from "../lib/clipboard";
import { agentLaunchMenuItems } from "../lib/agentLaunchMenu";
import { splitAgentArgs } from "../lib/agentsSettings";
import { agentDisplayNameForType } from "../lib/agentTitle";
import type {
  DropToPtyDescriptor,
  MidThreadSwitchRequest,
  PaneExecutionMode,
  StructuredTurnSummaryInput,
  StructuredTurnUsage,
} from "../lib/paneExecutionMode";
import type { ComposerHarnessChoices } from "../remote/chat/composer/composerTypes";
import { useShortcutOverrides, useShortcutPreset } from "../lib/shortcutOverrides";
import { isMacShortcutPlatform, shortcutLabel } from "../lib/shortcuts";
import { openContextMenu, type NativeMenuEntry } from "../lib/contextMenu";
import { createFileTabMenuHandlers } from "../lib/fileTabPaths";
import { getFilePreview } from "../lib/filePreviewTabRegistry";
import { revealPath } from "../lib/tauri";
import { plainError } from "../lib/userFacingError";
import {
  containsLeaf,
  isRedundantSplit as isRedundantPaneSplit,
  resolveSeam,
  type PaneDirection,
  type PaneNode,
  type PaneView,
  type ResolvedSeam,
} from "../state/paneTree";
import { BrowserPane } from "./BrowserPane";
import type { BrowserPaneDragHandleProps } from "./BrowserToolbar";
import { FilePreviewPane } from "./FilePreviewPane";
import { RemoteDesktopPane } from "./RemoteDesktopPane";
import { MailPane } from "./MailPane";
import { DagGraphView } from "./dag/DagGraphView";

const RemoteBrowserPane = React.lazy(() =>
  import("./RemoteBrowserPane").then((m) => ({ default: m.RemoteBrowserPane })),
);
import { TabBar } from "./TabBar";
import type { TabConnectionState } from "./tab-dnd/SortableTab";
import { useAdvancedFeatures } from "../lib/advancedFeatures";
import { NativeTerminalVisibilityProvider } from "../lib/nativeTerminalVisibility";
import { chatSupportedAgents, isChatSupportedAgent } from "../lib/paneChatPreferences";
import { useAttentionFrameEnabled } from "../lib/notificationSettings";
import { PaneEdgeDropZones } from "./tab-dnd/PaneEdgeDropZones";
import { resolveSplitEdgeForPoint } from "./tab-dnd/SplitEdgeDropZone";
import { TabGroupDropSurface } from "./tab-dnd/TabGroupDropSurface";
import {
  dropPriority,
  edgeToSplit,
  isWorkspaceDragData,
  isWorkspaceDropData,
  resolveWorkspaceDropCommand,
  type RedundantSplitCheck,
  type TabDropEdge,
  type WorkspaceDragData,
  type WorkspaceDropData,
} from "./tab-dnd/tabDragTypes";
import { TerminalPane } from "./TerminalPane";
import { actingSessionIds, useSupervisor } from "../lib/supervisor";
import { IconButton } from "./ui/IconButton";
import { groupOf } from "../lib/supervisorPanel/sessionAttention";

const MIN_PANE_SIZE_PX = 80;

/** Two clicks within this window and this slop on a divider count as one double-click. */
const DIVIDER_DOUBLE_CLICK_MS = 500;
const DIVIDER_DOUBLE_CLICK_SLOP_PX = 4;

function isInteractiveTarget(target: HTMLElement | null): boolean {
  return Boolean(
    target?.closest(
      "button, input, select, textarea:not([data-testid='native-terminal-focus-sink']), [contenteditable='true'], [role='search']",
    ),
  );
}

export const FALLBACK_SESSION: TerminalSession = {
  id: "",
  cwd: "",
  worktreePath: "",
  workspaceId: "",
  worktree: null,
  backendSessionId: null,
  lifecycle: "working",
};

export const workspaceCollisionDetection: CollisionDetection = (args) => createWorkspaceCollisionDetection()(args);

/**
 * The drag overlay keeps the activator offset of the full-size pane it grabbed, so once the
 * tab-mode preview shrinks to a bounded tab it drifts far from the pointer. Re-center the
 * bounded overlay on the cursor using the pointer position captured at drag start.
 */
export const snapOverlayToPointer: Modifier = ({
  activatorEvent,
  activeNodeRect,
  draggingNodeRect,
  windowRect,
  transform,
}) => {
  // Origin comes from the source pane the overlay is positioned at; size from the measured
  // (tab-bounded) wrapper. The returned transform is the delta from that origin.
  const overlayRect = draggingNodeRect ?? activeNodeRect;
  if (!activeNodeRect || !overlayRect || !activatorEvent) return transform;
  const activator = getEventCoordinates(activatorEvent);
  if (!activator) return transform;
  let x = transform.x + activator.x - activeNodeRect.left - overlayRect.width / 2;
  let y = transform.y + activator.y - activeNodeRect.top - overlayRect.height / 2;
  // Clamp the predicted absolute position (activeNodeRect + delta) so the whole preview stays
  // inside the viewport when the pointer is near an edge.
  if (windowRect) {
    const clamp = (value: number, min: number, max: number) => Math.min(Math.max(value, min), Math.max(min, max));
    x = clamp(x, -activeNodeRect.left, windowRect.width - activeNodeRect.left - overlayRect.width);
    y = clamp(y, -activeNodeRect.top, windowRect.height - activeNodeRect.top - overlayRect.height);
  }
  return { ...transform, x, y };
};

// Lets the tab-mode overlay wrapper shrink to its tab-sized child (bounded by min-w-tab/max-w-tab
// and h-tabbar) so the pointer-snap modifier measures a tab, not the full pane it was grabbed from.
const TAB_OVERLAY_STYLE: React.CSSProperties = { width: "max-content", height: "auto" };

/**
 * `isRedundantSplit` drops targets whose drop would rebuild the current tree, so the
 * edge preview never advertises a split that cannot happen.
 */
export function createWorkspaceCollisionDetection(
  isRedundantSplit?: RedundantSplitCheck,
): CollisionDetection {
  return (args) => {
    const activeData = args.active.data.current;
    if (!isWorkspaceDragData(activeData)) return pointerWithin(args);
    const containerDataById = new Map<UniqueIdentifier, unknown>();
    for (const container of args.droppableContainers) {
      containerDataById.set(container.id, container.data.current);
    }
    const pointer = args.pointerCoordinates;
    return pointerWithin(args)
      .filter((collision) => {
        const data = containerDataById.get(collision.id);
        if (!isWorkspaceDropData(data) || dropPriority(activeData, data) >= 100) return false;
        // Edge zones span their whole surface, so keep only the edge owning the pointer's
        // side of the center lines; without this every edge would collide at once.
        if (data.type === "pane-edge" || data.type === "group-edge") {
          const rect = args.droppableRects.get(collision.id);
          if (!pointer || !rect) return false;
          if (resolveSplitEdgeForPoint(pointer, rect) !== data.edge) return false;
        }
        return resolveWorkspaceDropCommand(activeData, data, isRedundantSplit) !== null;
      })
      .sort((left, right) => {
        const leftData = containerDataById.get(left.id);
        const rightData = containerDataById.get(right.id);
        if (!isWorkspaceDropData(leftData) || !isWorkspaceDropData(rightData)) return 0;
        return dropPriority(activeData, leftData) - dropPriority(activeData, rightData);
      });
  };
}

type SplitPaneOptions = {
  position?: "first" | "second";
  startup?: SpawnTerminalRequest["startup"];
  view?: PaneView;
};

type ChatAgent = { name: string; command: string; args: string };

export type ChatPrBadge = {
  readonly number: number;
  readonly label?: string;
  readonly url?: string | null;
  readonly state?: string;
};

export type RenderChatPaneArgs = {
  tabId: string;
  leafId: string;
  session: TerminalSession;
  agentType?: string | null;
  /** What the agent was last seen doing; null when nothing was observed. */
  activityState?: TerminalActivityState | null;
  active: boolean;
  visible: boolean;
  onShowTerminal: () => void;
  /** Starts the pane's session again; absent where the pane cannot be restarted. */
  onRestartPane?: () => void;
  title?: string;
  workspaceLabel?: string;
  branchName?: string | null;
  prBadge?: ChatPrBadge | null;
  onOpenFile?: (path: string, line?: number) => void;
  onOpenExternal?: (url: string, meta?: { readonly shiftKey?: boolean; readonly modifierKey?: boolean }) => void;
  continuationOffers?: readonly {
    readonly mode: AgentContinueMode;
    readonly available: boolean;
    readonly reason: string | null;
  }[];
  onContinueInNewPane?: (mode: AgentContinueMode) => void;
  continuationHeld?: boolean;
  /** The other agents this chat's model picker can start beside it. */
  harnessChoices?: ComposerHarnessChoices;
  /** Optional pane execution mode (`pty` default when absent). */
  executionMode?: PaneExecutionMode;
  /** Updates this pane's execution mode metadata (`pty` <-> `structured`). */
  onExecutionModeChange?: (mode: PaneExecutionMode) => void;
  /** Called when the user confirms a mid-thread harness/model switch in structured mode. */
  onMidThreadSwitch?: (request: MidThreadSwitchRequest) => void | Promise<void>;
  /** Called on one-click "Drop to raw terminal" with the resolved PTY resume/handoff descriptor. */
  onDropToRawTerminal?: (descriptor: DropToPtyDescriptor) => void;
  /** Optional cumulative structured session token/cost usage for the header pill. */
  structuredUsage?: StructuredTurnUsage | null;
  /** Optional recent turn excerpts used to seed the mid-thread handoff summary preview. */
  structuredRecentTurns?: readonly StructuredTurnSummaryInput[];
};

export type RenderChatPane = (args: RenderChatPaneArgs) => React.ReactNode;

type PaneChatProps = {
  /** Gates entering chat view; leaving it is always offered. */
  chatViewAvailable?: boolean;
  /** The project's panes run on another machine; only daemon-proxied panes serve chat there. */
  chatRemoteProject?: boolean;
  /** Names that machine in the pane's chat notices. */
  remoteHostLabel?: string;
  /** Workspace / project name forwarded to desktop chat header & empty hero. */
  chatWorkspaceLabel?: string;
  /** Active worktree branch name forwarded to desktop chat header. */
  chatBranchName?: string | null;
  /** Active worktree pull request badge forwarded to desktop chat header. */
  chatPrBadge?: ChatPrBadge | null;
  /** Open a file link from a chat turn in the desktop file preview surface. */
  onOpenChatFile?: (session: TerminalSession, leafId: string, path: string, line?: number) => void;
  /** Open an external link from a chat turn or PR pill. */
  onOpenChatExternal?: (session: TerminalSession, url: string, meta?: { readonly shiftKey?: boolean; readonly modifierKey?: boolean }) => void;
  onSetPaneView?: (tabId: string, leafId: string, view: PaneView) => void;
  onSetSessionExecutionMode?: (sessionId: string, mode: PaneExecutionMode) => void;
  /** Supplied by the owner of the chat pane. Without it no pane enters chat view. */
  renderChatPane?: RenderChatPane;
  /** Opens/splits an agent chat pane beside a browser pane ("Ask Agent" in unified browser header). */
  onAskBrowserAgent?: (tabId: string, browserTab?: BrowserTab) => void;
};

type TerminalSplitViewProps = {
  layout: LayoutState;
  sessions: Record<string, TerminalSession>;
  fileTabWorktreePath?: string | null;
  /** The workspace these tabs belong to; a browser pane reopens its session in it. */
  workspaceId?: string;
  /**
   * Platform of the host these tabs run on. Undefined means "unknown", which lets TabBar fall
   * back to this desktop's own platform.
   */
  targetHostPlatform?: string | null;
  onActivateTab?: (tabId: string) => void;
  onCloseTab?: (tabId: string) => void;
  onCloseOtherTabs?: (tabId: string) => void;
  onCloseTabsToRight?: (tabId: string) => void;
  onCloseTabsToLeft?: (tabId: string) => void;
  /** Legacy same-group API; dnd-kit uses onMoveTabToGroup instead. */
  onReorderTab?: (tabId: string, targetIndex: number) => void;
  onMoveTabToGroup?: (tabId: string, targetGroupId: string, targetIndex?: number) => void;
  onMoveTabToSplit?: (
    tabId: string,
    targetGroupId: string,
    direction: PaneDirection,
    position?: "first" | "second",
    targetPane?: { tabId: string; leafId: string },
  ) => void;
  onDetachPaneToTab?: (
    sourceTabId: string,
    leafId: string,
    targetGroupId?: string,
    targetIndex?: number,
  ) => string | null | void;
  onRenameTab?: (tabId: string, label: string) => void;
  onToggleTabPin?: (tabId: string, pinned: boolean) => void;
  onAddTab?: (shell?: string, profileId?: string | null) => void;
  onAddBrowserTab?: (url?: string, profileId?: string) => void;
  /** Multi-window: omit to hide the "Move to Window" tab menu entries. */
  onMoveTabToWindow?: (tabId: string, targetLabel: string | null) => void;
  listOtherWindows?: () => Promise<string[]>;
  /** Opens the picker of browser tabs on paired machines. Omit to hide its menu entry. */
  onAddRemoteBrowserTab?: () => void;
  onDuplicateBrowserTab?: (tabId: string, profileId?: string) => void;
  onOpenSettings?: () => void;
  onOpenCommandPalette?: () => void;
  agents?: Array<{ name: string; command: string; args: string; enabled?: boolean; available?: boolean }>;
  onLaunchAgent?: (agent: { name: string; command: string; args: string }, accountId?: string | null) => void;
  accountLaunchAvailable?: boolean;
  onNewChat?: (agent: ChatAgent) => void;
  onSplitChat?: (tabId: string, direction: PaneDirection, agent: ChatAgent) => void;
  defaultAgentId?: string | null;
  onNavigateBrowserTab?: (tabId: string, url: string, browserId?: string) => void;
  onReloadBrowserTab?: (tabId: string, browserId?: string, options?: BrowserReloadOptions) => void | Promise<void>;
  onSplitPane?: (tabId: string, leafId: string, direction: PaneDirection, options?: SplitPaneOptions) => void;
  /** Places a fresh browser surface beside this pane instead of in its own tab. */
  onSplitWithBrowser?: (tabId: string, leafId: string, direction: PaneDirection) => void;
  /** Places a remote desktop surface beside this pane instead of in its own tab. */
  onSplitWithRemoteDesktop?: (tabId: string, leafId: string, direction: PaneDirection) => void;
  /** Places the mail client beside this pane instead of in its own tab. */
  onSplitWithMail?: (tabId: string, leafId: string, direction: PaneDirection) => void;
  onClosePane?: (tabId: string, leafId: string) => void;
  /** Split browser `×` default: drop the split reference, keep the live tab in the store. */
  onDetachBrowserPane?: (browserId: string, tabId: string, leafId: string) => void;
  /** Context menu: reveal the same live session fullscreen in Browser mode. */
  onOpenBrowserFullscreen?: (browserId: string) => void;
  /** Context menu: the explicit destructive close (store tab + backend session). */
  onCloseBrowserSession?: (browserId: string) => void;
  onSetRatio?: (tabId: string, path: string, ratio: number, options?: { isolated?: boolean; seam?: ResolvedSeam | null }) => void;
  onSetGroupRatio?: (path: string, ratio: number) => void;
  onEqualizeGroupRun?: (path: string) => void;
  onEqualizePaneRun?: (tabId: string, path: string) => void;
  onSwapPanes?: (tabId: string, sourceLeafId: string, targetLeafId: string) => void;
  onFocusPane?: (tabId: string, leafId: string) => void;
  /** Zoom: make a leaf fill its tab while its siblings stay mounted, or restore the split. */
  onTogglePaneExpanded?: (tabId: string, leafId: string) => void;
  unreadTabIds?: Record<string, boolean>;
  activityByTabId?: Record<string, ActivitySummary | undefined>;
  activityBySessionId?: Record<string, TerminalActivity>;
  leadingSpacer?: number;
  /** Shown before the first tab group's tabs, after `leadingSpacer`. */
  tabStripLeading?: React.ReactNode;
  searchLeafId?: string | null;
  onCloseSearch?: () => void;
  onReconnectAgentSession?: (sessionId: string) => void;
  onReconnectSshSession?: (sessionId: string) => Promise<void> | void;
  onReconnectPairedSession?: (sessionId: string) => Promise<void> | void;
  onReconnectLocalSession?: (sessionId: string) => Promise<void> | void;
  onRefreshSessionIdentity?: (sessionId: string, onResult: (result: import("../state/workspaceStore").LocalRecoveryAdmissionResult) => void, targetWorkspaceId?: string, takeover?: boolean) => () => void;
  onOpenNewShell?: (sessionId: string, options?: { startNew?: boolean }) => void;
  /** Restart this pane's process in place, keeping its tab, pane and session id. */
  onRestartPane?: (sessionId: string) => void;
  onResetAgentState?: (tabId: string) => void;
  onBackendSessionUnavailable?: (
    sessionId: string,
    backendSessionId: string,
    reason: string,
    bindingKey?: string | null,
  ) => void;
} & PaneChatProps;

type DragFocusSnapshot = {
  activeTabId: string | null;
  focusedGroupId: string | null;
};

const NOOP = () => undefined;
const POINTER_SENSOR_OPTIONS = { activationConstraint: { distance: 12 } };
const KEYBOARD_SENSOR_OPTIONS = { coordinateGetter: sortableKeyboardCoordinates };

export function TerminalSplitView({
  layout,
  sessions,
  fileTabWorktreePath = null,
  workspaceId,
  targetHostPlatform = null,
  onActivateTab = NOOP,
  onCloseTab = NOOP,
  onCloseOtherTabs,
  onCloseTabsToRight,
  onCloseTabsToLeft,
  onReorderTab,
  onMoveTabToGroup,
  onMoveTabToSplit,
  onDetachPaneToTab,
  onRenameTab,
  onToggleTabPin,
  onAddTab = NOOP,
  onMoveTabToWindow,
  listOtherWindows,
  onAddBrowserTab,
  onAddRemoteBrowserTab,
  onDuplicateBrowserTab = NOOP,
  onOpenSettings,
  onOpenCommandPalette,
  agents,
  onLaunchAgent,
  accountLaunchAvailable,
  onNewChat,
  onSplitChat,
  chatViewAvailable = false,
  chatRemoteProject,
  remoteHostLabel,
  chatWorkspaceLabel,
  chatBranchName,
  chatPrBadge,
  onOpenChatFile,
  onOpenChatExternal,
  onSetPaneView,
  onSetSessionExecutionMode,
  renderChatPane,
  onAskBrowserAgent,
  defaultAgentId,
  onNavigateBrowserTab = NOOP,
  onReloadBrowserTab = NOOP,
  onSplitPane = NOOP,
  onSplitWithBrowser,
  onSplitWithRemoteDesktop,
  onSplitWithMail,
  onClosePane = NOOP,
  onDetachBrowserPane,
  onOpenBrowserFullscreen,
  onCloseBrowserSession,
  onSetRatio = NOOP,
  onSetGroupRatio = NOOP,
  onEqualizeGroupRun = NOOP,
  onEqualizePaneRun = NOOP,
  onSwapPanes = NOOP,
  onFocusPane = NOOP,
  onTogglePaneExpanded,
  unreadTabIds,
  activityByTabId,
  activityBySessionId,
  leadingSpacer = 0,
  tabStripLeading,
  searchLeafId,
  onCloseSearch,
  onReconnectAgentSession,
  onReconnectSshSession,
  onReconnectPairedSession,
  onReconnectLocalSession,
  onRefreshSessionIdentity,
  onOpenNewShell,
  onRestartPane,
  onResetAgentState,
  onBackendSessionUnavailable,
}: TerminalSplitViewProps) {
  const normalizedLayout = useMemo(() => normalizeLayout(layout), [layout]);
  // A split's focused leaf lives in layoutsByTabId, so a pane/session change must recompute the
  // tab labels even when the tabs array itself is unchanged.
  const tabDisplayById = useMemo(
    () => computeTerminalTabDisplay(normalizedLayout.tabs, normalizedLayout, sessions, activityBySessionId),
    [normalizedLayout.tabs, normalizedLayout.layoutsByTabId, sessions, activityBySessionId],
  );
  const groups = normalizedLayout.tabGroups ?? {};
  const groupLayout = normalizedLayout.tabGroupLayout ?? null;
  const firstGroupId = firstTabGroupId(groupLayout);
  const dragSnapshotRef = useRef<DragFocusSnapshot | null>(null);
  const activeDragRef = useRef<WorkspaceDragData | null>(null);
  const [activeDrag, setActiveDrag] = useState<WorkspaceDragData | null>(null);
  const [dropFeedbackLeafId, setDropFeedbackLeafId] = useState<string | null>(null);
  // When a pane hovers the tab row, its drag overlay previews as a tab instead of a pane.
  const [paneOverTabRow, setPaneOverTabRow] = useState(false);
  const previewedTabIdRef = useRef<string | null>(null);
  // A divider press owns the whole window until its pointer is released: the mask below keeps a
  // native surface from eating that release, and hiding the native surfaces keeps a browser
  // webview from painting over the live ratio.
  const [resizingDirection, setResizingDirection] = useState<PaneDirection | null>(null);
  const handleResizeStart = React.useCallback((direction: PaneDirection) => {
    setResizingDirection(direction);
  }, []);
  const handleResizeEnd = React.useCallback(() => {
    setResizingDirection(null);
  }, []);

  const sensors = useSensors(
    useSensor(PointerSensor, POINTER_SENSOR_OPTIONS),
    useSensor(KeyboardSensor, KEYBOARD_SENSOR_OPTIONS),
  );

  const isRedundantSplit: RedundantSplitCheck = ({ tabId, sourceLeafId, targetLeafId, direction, position }) => {
    const tab = normalizedLayout.tabs.find((candidate) => candidate.id === tabId);
    if (!tab) return false;
    const root = getTabPaneLayout(normalizedLayout, tab).root;
    return isRedundantPaneSplit(root, sourceLeafId, targetLeafId, direction, position);
  };
  const collisionDetection = React.useMemo(
    () => createWorkspaceCollisionDetection(isRedundantSplit),
    [normalizedLayout],
  );

  // A tab whose pane tree is a single leaf has no second pane to move a pane beside.
  const isSinglePaneTab = (tabId: string) => {
    const tabLayout = normalizedLayout.layoutsByTabId?.[tabId];
    return !tabLayout || tabLayout.root.type === "leaf";
  };

  const splitTerminalTab = (tabId: string, direction: PaneDirection) => {
    const tab = normalizedLayout.tabs.find((candidate) => candidate.id === tabId);
    if (!tab || !isTerminalTab(tab)) return;
    const tabLayout = getTabPaneLayout(normalizedLayout, tab);
    const targetLeafId = tabLayout.activeLeafId ?? firstLeafId(tabLayout.root);
    onSplitPane(tab.id, targetLeafId, direction);
  };

  const restoreDragFocus = () => {
    const snapshot = dragSnapshotRef.current;
    if (snapshot?.activeTabId) onActivateTab(snapshot.activeTabId);
  };

  const clearDragState = () => {
    activeDragRef.current = null;
    setActiveDrag(null);
    setDropFeedbackLeafId(null);
    setPaneOverTabRow(false);
    dragSnapshotRef.current = null;
    previewedTabIdRef.current = null;
  };

  const handleDragStart = (event: DragStartEvent) => {
    const data = event.active.data.current;
    if (!isWorkspaceDragData(data)) return;
    activeDragRef.current = data;
    setActiveDrag(data);
    dragSnapshotRef.current = {
      activeTabId: normalizedLayout.activeTabId,
      focusedGroupId: normalizedLayout.focusedGroupId ?? null,
    };
    previewedTabIdRef.current = null;
  };

  const handleDragOver = (event: DragOverEvent) => {
    const active = activeDragRef.current;
    const overData = event.over?.data.current;

    // Drop feedback is painted by the hovered pane only, and a native terminal surface
    // would cover it, so exactly that one pane yields its surface while it is targeted.
    setDropFeedbackLeafId(
      isWorkspaceDropData(overData) && (overData.type === "pane-edge" || overData.type === "pane-leaf")
        ? overData.leafId
        : null,
    );

    if (active?.type === "pane") {
      setPaneOverTabRow(
        isWorkspaceDropData(overData) && (overData.type === "tab" || overData.type === "tab-strip"),
      );
    }

    if (!active || active.type !== "tab" || !isWorkspaceDropData(overData)) return;

    let previewTabId: string | null = null;
    if (overData.type === "tab" || overData.type === "pane-edge" || overData.type === "pane-leaf") {
      previewTabId = overData.tabId;
    }
    if (overData.type === "group-body" || overData.type === "group-edge") {
      previewTabId = groups[overData.groupId]?.activeTabId ?? groups[overData.groupId]?.tabIds[0] ?? null;
    }
    if (
      !previewTabId ||
      previewTabId === active.tabId ||
      previewTabId === normalizedLayout.activeTabId ||
      previewedTabIdRef.current === previewTabId
    )
      return;
    previewedTabIdRef.current = previewTabId;
    onActivateTab(previewTabId);
  };

  const executeDrop = (active: WorkspaceDragData, over: WorkspaceDropData | null) => {
    const command = resolveWorkspaceDropCommand(active, over, isRedundantSplit);
    if (!command) return false;

    switch (command.type) {
      case "move-tab-to-group": {
        if (onMoveTabToGroup) {
          onMoveTabToGroup(command.tabId, command.targetGroupId, command.targetIndex);
          return true;
        }
        if (active.type === "tab" && command.targetGroupId === active.groupId && command.targetIndex !== undefined) {
          onReorderTab?.(command.tabId, command.targetIndex);
          return Boolean(onReorderTab);
        }
        return false;
      }
      case "move-tab-to-split":
        onMoveTabToSplit?.(command.tabId, command.targetGroupId, command.direction, command.position);
        return Boolean(onMoveTabToSplit);
      case "move-tab-to-pane-split": {
        const targetGroupId =
          Object.values(groups).find((g) => g.tabIds.includes(command.targetTabId))?.id ??
          firstGroupId ??
          "";
        if (command.sourceTabId === command.targetTabId) {
          // Dropping a tab on an edge of its own only pane has nowhere to split from: the pane it
          // would move beside is the pane it already fills, so spawning one would duplicate it.
          if (isSinglePaneTab(command.sourceTabId)) return false;
          onSplitPane(command.targetTabId, command.targetLeafId, command.direction, {
            position: command.position,
          });
          return true;
        }
        onMoveTabToSplit?.(
          command.sourceTabId,
          targetGroupId,
          command.direction,
          command.position,
          { tabId: command.targetTabId, leafId: command.targetLeafId },
        );
        return Boolean(onMoveTabToSplit);
      }
      case "move-pane-to-pane-split": {
        const targetGroupId =
          Object.values(groups).find((g) => g.tabIds.includes(command.targetTabId))?.id ??
          firstGroupId ??
          "";
        if (isSinglePaneTab(command.sourceTabId)) {
          onMoveTabToSplit?.(
            command.sourceTabId,
            targetGroupId,
            command.direction,
            command.position,
            { tabId: command.targetTabId, leafId: command.targetLeafId },
          );
          return Boolean(onMoveTabToSplit);
        }
        const sourceGroupId =
          Object.values(groups).find((g) => g.tabIds.includes(command.sourceTabId))?.id ??
          firstGroupId ??
          "";
        const detachedTabId = onDetachPaneToTab?.(command.sourceTabId, command.sourceLeafId, sourceGroupId);
        if (typeof detachedTabId !== "string" || !detachedTabId) return false;
        onMoveTabToSplit?.(
          detachedTabId,
          targetGroupId,
          command.direction,
          command.position,
          { tabId: command.targetTabId, leafId: command.targetLeafId },
        );
        return true;
      }
      case "detach-pane-to-tab":
        onDetachPaneToTab?.(command.sourceTabId, command.leafId, command.targetGroupId, command.targetIndex);
        return Boolean(onDetachPaneToTab);
      case "swap-panes":
        onSwapPanes(command.tabId, command.sourceLeafId, command.targetLeafId);
        return true;
    }
  };

  const handleDragEnd = (event: DragEndEvent) => {
    const active = activeDragRef.current;
    const overData = event.over?.data.current;
    const handled = active && isWorkspaceDropData(overData) ? executeDrop(active, overData) : false;
    if (!handled) restoreDragFocus();
    clearDragState();
  };

  const handleDragCancel = (_event: DragCancelEvent) => {
    restoreDragFocus();
    clearDragState();
  };

  const isMac = isMacShortcutPlatform();
  const { overrides: shortcutOverrides } = useShortcutOverrides();
  const { preset: shortcutPreset } = useShortcutPreset(isMac);
  const paletteChord = onOpenCommandPalette
    ? shortcutLabel("commandPalette.open", isMac, shortcutOverrides, shortcutPreset)
    : "";
  const commandPaletteAction = useMemo(
    () =>
      onOpenCommandPalette ? (
        <IconButton
          data-testid="tabbar-command-palette-button"
          label="Command palette"
          title={paletteChord ? `Command palette (${paletteChord})` : "Command palette"}
          data-shortcut="commandPalette.open"
          size="sm"
          className="no-drag"
          onClick={onOpenCommandPalette}
        >
          <Command className="size-3.5" aria-hidden="true" />
        </IconButton>
      ) : undefined,
    [onOpenCommandPalette, paletteChord],
  );

  const resolvedAccountLaunchAvailable =
    accountLaunchAvailable ??
    !(chatRemoteProject || isRemoteWorkspaceId(workspaceId) || isPairedWorkspaceId(workspaceId));
  const hasAccountBackedAgent = useMemo(
    () =>
      (agents ?? []).some(
        (agent) =>
          agent.enabled !== false &&
          agent.available !== false &&
          accountProviderOf(agent.name) !== null,
      ),
    [agents],
  );
  // Load saved local account profiles once for the whole split view rather than once per TabBar.
  const agentAccountProfiles = useAgentAccountProfiles(
    resolvedAccountLaunchAvailable && Boolean(onLaunchAgent) && hasAccountBackedAgent,
  );

  const sharedGroupProps: Omit<TabGroupViewProps, "groupId" | "leadingSpacer" | "tabStripLeading" | "tabStripActions"> = {
    layout: normalizedLayout,
    groups,
    sessions,
    fileTabWorktreePath,
    workspaceId,
    targetHostPlatform,
    onActivateTab,
    onCloseTab,
    onCloseOtherTabs,
    onCloseTabsToRight,
    onCloseTabsToLeft,
    onRenameTab,
    onToggleTabPin,
    onAddTab,
    onMoveTabToWindow,
    listOtherWindows,
    onAddBrowserTab,
    onAddRemoteBrowserTab,
    onDuplicateBrowserTab,
    onOpenSettings,
    agents,
    onLaunchAgent,
    accountLaunchAvailable: resolvedAccountLaunchAvailable,
    agentAccountProfiles,
    onNewChat,
    onSplitChat,
    chatViewAvailable,
    chatRemoteProject,
    remoteHostLabel,
    chatWorkspaceLabel,
    chatBranchName,
    chatPrBadge,
    onOpenChatFile,
    onOpenChatExternal,
    onSetPaneView,
    onSetSessionExecutionMode,
    renderChatPane,
    onAskBrowserAgent,
    defaultAgentId,
    onNavigateBrowserTab,
    onReloadBrowserTab,
    onSplitPane,
    onSplitWithBrowser,
    onSplitWithRemoteDesktop,
    onSplitWithMail,
    onMoveTabToSplit,
    onClosePane,
    onDetachBrowserPane,
    onOpenBrowserFullscreen,
    onCloseBrowserSession,
    onSetRatio,
    onEqualizePaneRun,
    onSwapPanes,
    onFocusPane,
    onTogglePaneExpanded,
    unreadTabIds,
    activityByTabId,
    activityBySessionId,
    tabDisplayById,
    searchLeafId,
    onCloseSearch,
    onReconnectAgentSession,
    onReconnectSshSession,
    onReconnectPairedSession,
    onReconnectLocalSession,
    onRefreshSessionIdentity,
    onOpenNewShell,
  onRestartPane,
    onResetAgentState,
    onBackendSessionUnavailable,
    splitTerminalTab,
    browserPanesVisible: activeDrag === null && resizingDirection === null,
    onResizeStart: handleResizeStart,
    onResizeEnd: handleResizeEnd,
    dropFeedbackLeafId,
  };

  // A pane drag is named after its tab: a browser pane is not a "Terminal pane".
  const dragTabLabel = activeDrag ? normalizedLayout.tabs.find((tab) => tab.id === activeDrag.tabId)?.label : undefined;
  const overlay: { kind: "tab" | "pane"; label: string } | null =
    activeDrag?.type === "tab"
      ? { kind: "tab", label: dragTabLabel ?? "Tab" }
      : activeDrag?.type === "pane"
        ? { kind: paneOverTabRow ? "tab" : "pane", label: dragTabLabel ?? "Pane" }
        : null;

  return (
    <DndContext
      sensors={sensors}
      collisionDetection={collisionDetection}
      onDragStart={handleDragStart}
      onDragOver={handleDragOver}
      onDragEnd={handleDragEnd}
      onDragCancel={handleDragCancel}
    >
      <div className="relative flex flex-1 flex-col overflow-hidden bg-terminal" data-testid="terminal-layout">
        {groupLayout ? (
          <TabGroupLayoutRenderer
            node={groupLayout}
            path=""
            firstGroupId={firstGroupId}
            leadingSpacer={leadingSpacer}
            tabStripLeading={tabStripLeading}
            tabStripActions={commandPaletteAction}
            onSetGroupRatio={onSetGroupRatio}
            onEqualizeGroupRun={onEqualizeGroupRun}
            onResizeStart={handleResizeStart}
            onResizeEnd={handleResizeEnd}
            groupProps={sharedGroupProps}
          />
        ) : (
          <TabBar
            tabs={[]}
            activeTabId=""
            tabDisplayById={tabDisplayById}
            targetHostPlatform={targetHostPlatform}
            onActivate={onActivateTab}
            onClose={onCloseTab}
            onAdd={onAddTab}
            onAddBrowser={onAddBrowserTab}
            onAddRemoteBrowser={onAddRemoteBrowserTab}
            onDuplicateBrowser={onDuplicateBrowserTab}
            onOpenSettings={onOpenSettings}
            agents={agents}
            onLaunchAgent={onLaunchAgent}
            accountLaunchAvailable={resolvedAccountLaunchAvailable}
            agentAccountProfiles={agentAccountProfiles}
            onNewChat={onNewChat}
            defaultAgentId={defaultAgentId}
            leadingSpacer={leadingSpacer}
            leading={tabStripLeading}
            actions={commandPaletteAction}
          />
        )}
      </div>
      {resizingDirection !== null ? (
        // The mask swallows the pointerup so a native surface under the cursor cannot eat it and
        // leave the resize (and the full-screen mask) stuck forever. It is aria-hidden because it
        // is not a real dialog, so it opts in explicitly: hidden surfaces no longer suppress pane
        // input, but this one must keep making native surfaces yield.
        <div
          role="dialog"
          aria-hidden="true"
          data-native-terminal-force-yield="true"
          data-testid="pane-resize-mask"
          className={resizingDirection === "horizontal" ? "fixed inset-0 z-50 cursor-col-resize" : "fixed inset-0 z-50 cursor-row-resize"}
        />
      ) : null}
      <DragOverlay
        dropAnimation={null}
        modifiers={overlay?.kind === "tab" ? [snapOverlayToPointer] : undefined}
        style={overlay?.kind === "tab" ? TAB_OVERLAY_STYLE : undefined}
      >
        {overlay ? (
          <div
            data-testid="workspace-drag-overlay"
            data-preview-kind={overlay.kind}
            className={
              overlay.kind === "tab"
                ? "flex h-tabbar min-w-tab max-w-tab items-center gap-1.5 truncate rounded border border-border bg-accent px-2 text-[12px] text-foreground shadow-lg"
                : "rounded border border-border bg-card px-3 py-1.5 text-xs text-foreground shadow-lg"
            }
          >
            {overlay.label}
          </div>
        ) : null}
      </DragOverlay>
    </DndContext>
  );
}

type TabGroupLayoutRendererProps = {
  node: TabGroupLayoutNode;
  path: string;
  firstGroupId: string | null;
  leadingSpacer: number;
  tabStripLeading: React.ReactNode;
  tabStripActions?: React.ReactNode;
  onSetGroupRatio: (path: string, ratio: number) => void;
  onEqualizeGroupRun: (path: string) => void;
  onResizeStart: (direction: PaneDirection) => void;
  onResizeEnd: () => void;
  groupProps: Omit<TabGroupViewProps, "groupId" | "leadingSpacer" | "tabStripLeading" | "tabStripActions">;
};

function TabGroupLayoutRenderer({ node, path, firstGroupId, leadingSpacer, tabStripLeading, tabStripActions, onSetGroupRatio, onEqualizeGroupRun, onResizeStart, onResizeEnd, groupProps }: TabGroupLayoutRendererProps) {
  if (node.type === "group") {
    return (
      <TabGroupView
        {...groupProps}
        groupId={node.groupId}
        leadingSpacer={node.groupId === firstGroupId ? leadingSpacer : 0}
        tabStripLeading={node.groupId === firstGroupId ? tabStripLeading : null}
        tabStripActions={node.groupId === firstGroupId ? tabStripActions : undefined}
      />
    );
  }

  const isHorizontal = node.direction === "horizontal";
  const ratio = node.ratio ?? 0.5;
  return (
    <div
      className={`relative flex h-full w-full min-h-0 min-w-0 overflow-hidden ${isHorizontal ? "flex-row" : "flex-col"}`}
      data-testid="tab-group-split"
      data-direction={node.direction}
    >
      <div className="relative min-h-0 min-w-0 overflow-hidden" style={{ flexBasis: `${ratio * 100}%`, flexGrow: 0, flexShrink: 0 }}>
        <TabGroupLayoutRenderer
          node={node.first}
          path={path ? `${path}.first` : "first"}
          firstGroupId={firstGroupId}
          leadingSpacer={leadingSpacer}
          tabStripLeading={tabStripLeading}
          tabStripActions={tabStripActions}
          onSetGroupRatio={onSetGroupRatio}
          onEqualizeGroupRun={onEqualizeGroupRun}
          onResizeStart={onResizeStart}
          onResizeEnd={onResizeEnd}
          groupProps={groupProps}
        />
      </div>
      <PaneResizeDivider
        direction={node.direction}
        ratio={ratio}
        ariaLabel="Resize tab groups"
        onResizeStart={onResizeStart}
        onResizeEnd={onResizeEnd}
        onRatioChange={(newRatio) => onSetGroupRatio(path, newRatio)}
        onEqualize={() => onEqualizeGroupRun(path)}
      />
      <div className="relative min-h-0 min-w-0 flex-1 overflow-hidden" style={{ flexBasis: `${(1 - ratio) * 100}%`, flexGrow: 1, flexShrink: 1 }}>
        <TabGroupLayoutRenderer
          node={node.second}
          path={path ? `${path}.second` : "second"}
          firstGroupId={firstGroupId}
          leadingSpacer={leadingSpacer}
          tabStripLeading={tabStripLeading}
          tabStripActions={tabStripActions}
          onSetGroupRatio={onSetGroupRatio}
          onEqualizeGroupRun={onEqualizeGroupRun}
          onResizeStart={onResizeStart}
          onResizeEnd={onResizeEnd}
          groupProps={groupProps}
        />
      </div>
    </div>
  );
}

type TabGroupViewProps = {
  groupId: string;
  layout: LayoutState;
  groups: Record<string, TabGroup>;
  sessions: Record<string, TerminalSession>;
  fileTabWorktreePath?: string | null;
  workspaceId?: string;
  targetHostPlatform?: string | null;
  leadingSpacer: number;
  tabStripLeading: React.ReactNode;
  tabStripActions?: React.ReactNode;
  onActivateTab: (tabId: string) => void;
  onCloseTab: (tabId: string) => void;
  onCloseOtherTabs?: (tabId: string) => void;
  onCloseTabsToRight?: (tabId: string) => void;
  onCloseTabsToLeft?: (tabId: string) => void;
  onRenameTab?: (tabId: string, label: string) => void;
  onToggleTabPin?: (tabId: string, pinned: boolean) => void;
  onAddTab: (shell?: string, profileId?: string | null) => void;
  onMoveTabToWindow?: (tabId: string, targetLabel: string | null) => void;
  listOtherWindows?: () => Promise<string[]>;
  onAddBrowserTab?: (url?: string, profileId?: string) => void;
  onAddRemoteBrowserTab?: () => void;
  onDuplicateBrowserTab: (tabId: string, profileId?: string) => void;
  onOpenSettings?: () => void;
  agents?: Array<{ name: string; command: string; args: string; enabled?: boolean; available?: boolean }>;
  onLaunchAgent?: (agent: { name: string; command: string; args: string }, accountId?: string | null) => void;
  accountLaunchAvailable?: boolean;
  agentAccountProfiles?: readonly AgentAccountProfile[];
  onNewChat?: (agent: ChatAgent) => void;
  onSplitChat?: (tabId: string, direction: PaneDirection, agent: ChatAgent) => void;
  defaultAgentId?: string | null;
  onNavigateBrowserTab: (tabId: string, url: string, browserId?: string) => void;
  onReloadBrowserTab: (tabId: string, browserId?: string, options?: BrowserReloadOptions) => void | Promise<void>;
  onSplitPane: (tabId: string, leafId: string, direction: PaneDirection, options?: SplitPaneOptions) => void;
  onMoveTabToSplit?: (
    tabId: string,
    targetGroupId: string,
    direction: PaneDirection,
    position?: "first" | "second",
    targetPane?: { tabId: string; leafId: string },
  ) => void;
  /** Places a browser surface beside a pane of this group instead of in its own tab. */
  onSplitWithBrowser?: (tabId: string, leafId: string, direction: PaneDirection) => void;
  /** Places a remote desktop surface beside a pane of this group instead of in its own tab. */
  onSplitWithRemoteDesktop?: (tabId: string, leafId: string, direction: PaneDirection) => void;
  /** Places the mail client beside a pane of this group instead of in its own tab. */
  onSplitWithMail?: (tabId: string, leafId: string, direction: PaneDirection) => void;
  onClosePane: (tabId: string, leafId: string) => void;
  onDetachBrowserPane?: (browserId: string, tabId: string, leafId: string) => void;
  onOpenBrowserFullscreen?: (browserId: string) => void;
  onCloseBrowserSession?: (browserId: string) => void;
  onSetRatio: (tabId: string, path: string, ratio: number, options?: { isolated?: boolean; seam?: ResolvedSeam | null }) => void;
  onEqualizePaneRun: (tabId: string, path: string) => void;
  onSwapPanes: (tabId: string, sourceLeafId: string, targetLeafId: string) => void;
  onFocusPane: (tabId: string, leafId: string) => void;
  /** Zoom: make a leaf of this group fill its tab while its siblings stay mounted. */
  onTogglePaneExpanded?: (tabId: string, leafId: string) => void;
  unreadTabIds?: Record<string, boolean>;
  activityByTabId?: Record<string, ActivitySummary | undefined>;
  activityBySessionId?: Record<string, TerminalActivity>;
  tabDisplayById?: Record<string, TerminalTabDisplay | undefined>;
  searchLeafId?: string | null;
  onCloseSearch?: () => void;
  onReconnectAgentSession?: (sessionId: string) => void;
  onReconnectSshSession?: (sessionId: string) => Promise<void> | void;
  onReconnectPairedSession?: (sessionId: string) => Promise<void> | void;
  onReconnectLocalSession?: (sessionId: string) => Promise<void> | void;
  onRefreshSessionIdentity?: (sessionId: string, onResult: (result: import("../state/workspaceStore").LocalRecoveryAdmissionResult) => void, targetWorkspaceId?: string, takeover?: boolean) => () => void;
  onOpenNewShell?: (sessionId: string, options?: { startNew?: boolean }) => void;
  /** Restart this pane's process in place, keeping its tab, pane and session id. */
  onRestartPane?: (sessionId: string) => void;
  onBackendSessionUnavailable?: (
    sessionId: string,
    backendSessionId: string,
    reason: string,
    bindingKey?: string | null,
  ) => void;
  splitTerminalTab: (tabId: string, direction: PaneDirection) => void;
  onResetAgentState?: (tabId: string) => void;
  browserPanesVisible: boolean;
  onResizeStart: (direction: PaneDirection) => void;
  onResizeEnd: () => void;
  dropFeedbackLeafId: string | null;
} & PaneChatProps;

function TabGroupView({
  groupId,
  layout,
  groups,
  sessions,
  fileTabWorktreePath = null,
  workspaceId,
  targetHostPlatform = null,
  leadingSpacer,
  tabStripLeading,
  tabStripActions,
  onActivateTab,
  onCloseTab,
  onCloseOtherTabs,
  onCloseTabsToRight,
  onCloseTabsToLeft,
  onRenameTab,
  onToggleTabPin,
  onResetAgentState,
  onAddTab,
  onMoveTabToWindow,
  listOtherWindows,
  onAddBrowserTab,
  onAddRemoteBrowserTab,
  onDuplicateBrowserTab,
  onOpenSettings,
  agents,
  onLaunchAgent,
  accountLaunchAvailable,
  agentAccountProfiles,
  onNewChat,
  onSplitChat,
  chatViewAvailable,
  chatRemoteProject,
  remoteHostLabel,
  chatWorkspaceLabel,
  chatBranchName,
  chatPrBadge,
  onOpenChatFile,
  onOpenChatExternal,
  onSetPaneView,
  onSetSessionExecutionMode,
  renderChatPane,
  onAskBrowserAgent,
  defaultAgentId,
  onNavigateBrowserTab,
  onReloadBrowserTab,
  onSplitPane,
  onSplitWithBrowser,
  onSplitWithRemoteDesktop,
  onSplitWithMail,
  onMoveTabToSplit,
  onClosePane,
  onSetRatio,
  onEqualizePaneRun,
  onSwapPanes,
  onFocusPane,
  onTogglePaneExpanded,
  onDetachBrowserPane,
  onOpenBrowserFullscreen,
  onCloseBrowserSession,
  unreadTabIds,
  activityByTabId,
  activityBySessionId,
  tabDisplayById,
  searchLeafId,
  onCloseSearch,
  onReconnectAgentSession,
  onReconnectSshSession,
  onReconnectPairedSession,
  onReconnectLocalSession,
  onRefreshSessionIdentity,
  onOpenNewShell,
  onRestartPane,
  onBackendSessionUnavailable,
  splitTerminalTab,
  browserPanesVisible,
  onResizeStart,
  onResizeEnd,
  dropFeedbackLeafId,
}: TabGroupViewProps) {
  const group = groups[groupId];
  const tabById = new Map(layout.tabs.map((tab) => [tab.id, tab]));
  const tabs = (group?.tabIds ?? []).map((tabId) => tabById.get(tabId)).filter((tab): tab is WorkspaceTab => Boolean(tab));
  // Hooks run before the missing-group return so every render calls them in the same order.
  const { snapshot: supervisor, now: supervisorNow } = useSupervisor();
  const supervisorActingTabIds = useMemo(() => {
    const acting = actingSessionIds(supervisor, supervisorNow);
    const ids: Record<string, boolean> = {};
    for (const tab of tabs) {
      if (!isTerminalTab(tab)) continue;
      const backend = sessions[tab.sessionId]?.backendSessionId;
      if (backend && acting.has(backend)) ids[tab.id] = true;
    }
    return ids;
  }, [supervisor, supervisorNow, tabs, sessions]);
  const fileTabMenuHandlers = useMemo(
    () =>
      createFileTabMenuHandlers({
        tabs,
        worktreePath: fileTabWorktreePath,
        getController: getFilePreview,
        reveal: revealPath,
      }),
    [tabs, fileTabWorktreePath],
  );
  const defaultAskAgent = useMemo(
    () =>
      agents?.find((a) => a.name === defaultAgentId && a.enabled && a.available && isLaunchableChatAgent(a.name))
      ?? agents?.find((a) => a.enabled && a.available && isLaunchableChatAgent(a.name))
      ?? null,
    [agents, defaultAgentId],
  );
  const handleAskBrowserAgent = useCallback(
    (targetTabId: string, _browserTab?: BrowserTab) => {
      if (defaultAskAgent && onSplitChat) {
        onSplitChat(targetTabId, "horizontal", defaultAskAgent);
      }
    },
    [defaultAskAgent, onSplitChat],
  );

  if (!group) return null;
  const connectionStateByTabId: Record<string, TabConnectionState> = {};
  const connectionRank: Record<TabConnectionState, number> = { reconnecting: 1, disconnected: 2, blocked: 3 };
  for (const tab of tabs) {
    const tabLayout = layout.layoutsByTabId?.[tab.id];
    const sessionIds = new Set<string>(Object.values(tabLayout?.sessionIdsByLeafId ?? {}));
    if (isTerminalTab(tab)) sessionIds.add(tab.sessionId);
    let worst: TabConnectionState | undefined;
    for (const sid of sessionIds) {
      const session = sessions[sid];
      if (!session || isStandbyBackendSessionId(session.backendSessionId)) continue;
      let state: TabConnectionState | undefined;
      if (paneHolder(session)) {
        // The machine answers; another device controls the pane.
        continue;
      }
      if (session.recoveryState?.phase === "blocked" || isOpenElsewhere(session)) {
        state = "blocked";
      } else if (
        session.recoveryState?.phase === "recovering" ||
        session.remoteConnectionState === "reconnecting"
      ) {
        state = "reconnecting";
      } else if (
        session.remoteConnectionState === "disconnected" ||
        session.remoteConnectionState === "missing" ||
        session.remoteConnectionState === "expired" ||
        session.remoteConnectionState === "legacyLost"
      ) {
        state = "disconnected";
      }
      if (state && (!worst || connectionRank[state] > connectionRank[worst])) worst = state;
    }
    if (worst) connectionStateByTabId[tab.id] = worst;
  }
  const activeTab = tabs.find((tab) => tab.id === group.activeTabId) ?? tabs[0] ?? null;
  const isFocused = layout.focusedGroupId === groupId;

  // Same leaf resolution as a shell split, but the new pane is a browser or a remote desktop
  // surface. Kept separate from `splitTerminalTab` so a missing handler hides the menu item
  // instead of silently spawning a shell where the user asked for a browser.
  const splitTabWith = (
    tabId: string,
    direction: PaneDirection,
    handler: ((tabId: string, leafId: string, direction: PaneDirection) => void) | undefined,
  ) => {
    if (!handler) return;
    const tab = tabs.find((candidate) => candidate.id === tabId);
    if (!tab || !isTerminalTab(tab)) return;
    const tabLayout = getTabPaneLayout(layout, tab);
    handler(tab.id, tabLayout.activeLeafId ?? firstLeafId(tabLayout.root), direction);
  };

  const focusGroup = () => {
    if (activeTab) onActivateTab(activeTab.id);
  };

  const moveTabToSplitEdge = (tabId: string, edge: TabDropEdge) => {
    const { direction, position } = edgeToSplit(edge);
    onMoveTabToSplit?.(tabId, groupId, direction, position);
  };

  return (
    <div
      className={`relative flex h-full w-full min-h-0 min-w-0 flex-col overflow-hidden bg-terminal ${isFocused ? "" : "opacity-95"}`}
      data-testid="tab-group-panel"
      data-tab-group-panel-id={groupId}
      onPointerDown={focusGroup}
      onFocusCapture={focusGroup}
    >
      <TabBar
        groupId={groupId}
        tabs={tabs}
        activeTabId={activeTab?.id ?? ""}
        unreadTabIds={unreadTabIds}
        activityByTabId={activityByTabId}
        supervisorActingTabIds={supervisorActingTabIds}
        connectionStateByTabId={connectionStateByTabId}
        tabDisplayById={tabDisplayById}
        targetHostPlatform={targetHostPlatform}
        {...fileTabMenuHandlers}
        onActivate={onActivateTab}
        onClose={onCloseTab}
        onCloseOthers={onCloseOtherTabs}
        onCloseToRight={onCloseTabsToRight}
        onCloseToLeft={onCloseTabsToLeft}
        onRenameTab={onRenameTab}
        onTogglePin={onToggleTabPin}
        onMoveTabToWindow={onMoveTabToWindow}
        listOtherWindows={listOtherWindows}
        onResetAgentState={onResetAgentState}
        onRestartPane={onRestartPane}
        sessionIdForLifecycle={(tab) => focusedPaneSessionId(layout, tab)}
        onSplitRight={(tabId) => splitTerminalTab(tabId, "horizontal")}
        onSplitDown={(tabId) => splitTerminalTab(tabId, "vertical")}
        onSplitWithBrowser={
          onSplitWithBrowser ? (tabId, direction) => splitTabWith(tabId, direction, onSplitWithBrowser) : undefined
        }
        onSplitWithRemoteDesktop={
          onSplitWithRemoteDesktop
            ? (tabId, direction) => splitTabWith(tabId, direction, onSplitWithRemoteDesktop)
            : undefined
        }
        onSplitWithMail={
          onSplitWithMail ? (tabId, direction) => splitTabWith(tabId, direction, onSplitWithMail) : undefined
        }
        onMoveTabToSplit={moveTabToSplitEdge}
        onAdd={(shell, profileId) => {
          focusGroup();
          if (profileId !== undefined) {
            onAddTab(shell, profileId);
          } else if (shell !== undefined) {
            onAddTab(shell);
          } else {
            onAddTab();
          }
        }}
        onAddBrowser={
          onAddBrowserTab
            ? (url, profileId) => {
                focusGroup();
                onAddBrowserTab(url, profileId);
              }
            : undefined
        }
        onAddRemoteBrowser={
          onAddRemoteBrowserTab
            ? () => {
                focusGroup();
                onAddRemoteBrowserTab();
              }
            : undefined
        }
        onDuplicateBrowser={onDuplicateBrowserTab}
        onOpenSettings={onOpenSettings}
        agents={agents}
        defaultAgentId={defaultAgentId}
        onLaunchAgent={
          onLaunchAgent
            ? (...launch) => {
                focusGroup();
                onLaunchAgent(...launch);
              }
            : undefined
        }
        accountLaunchAvailable={accountLaunchAvailable}
        agentAccountProfiles={agentAccountProfiles}
        onNewChat={
          onNewChat
            ? (agent) => {
                focusGroup();
                onNewChat(agent);
              }
            : undefined
        }
        onSplitChat={onSplitChat}
        leadingSpacer={leadingSpacer}
        leading={tabStripLeading}
        actions={tabStripActions}
      />

      <TabGroupDropSurface groupId={groupId}>
        {!activeTab
          ? null
          : tabs.map((tab) => {
              const tabLayout = getTabPaneLayout(layout, tab);
              if (!tabLayout) return null;
              const isTabActive = tab.id === activeTab.id;
              return (
                <div
                  key={tab.id}
                  className={`h-full w-full min-h-0 min-w-0 ${isTabActive ? "" : "hidden"}`}
                  style={{ display: isTabActive ? undefined : "none" }}
                  data-tab-pane-container={tab.id}
                  data-tab-pane-active={isTabActive}
                >
                  <PaneRenderer
                    node={tabLayout.root}
                    tab={tab}
                    tabLayout={tabLayout}
                    tabVisible={isTabActive}
                    expandedLeafId={tabLayout.expandedLeafId ?? null}
                    sessions={sessions}
                    workspaceId={workspaceId}
                    activityBySessionId={activityBySessionId}
                    groupFocused={isFocused && isTabActive}
                    browserPanesVisible={browserPanesVisible && isTabActive}
                    onResizeStart={onResizeStart}
                    onResizeEnd={onResizeEnd}
                    dropFeedbackLeafId={isTabActive ? dropFeedbackLeafId : null}
                    onNavigateBrowserTab={onNavigateBrowserTab}
                    onReloadBrowserTab={onReloadBrowserTab}
                    path=""
                    searchLeafId={isTabActive ? searchLeafId : undefined}
                    onCloseSearch={onCloseSearch}
                    onReconnectAgentSession={onReconnectAgentSession}
                    onReconnectSshSession={onReconnectSshSession}
                    onReconnectPairedSession={onReconnectPairedSession}
                    onReconnectLocalSession={onReconnectLocalSession}
                    onRefreshSessionIdentity={onRefreshSessionIdentity}
                    onOpenNewShell={onOpenNewShell}
                    onRestartPane={onRestartPane}
                    onBackendSessionUnavailable={onBackendSessionUnavailable}
                    onSplitPane={onSplitPane}
                    onClosePane={onClosePane}
                    onSetRatio={onSetRatio}
                    onEqualizePaneRun={onEqualizePaneRun}
                    onSwapPanes={onSwapPanes}
                    onTogglePaneExpanded={onTogglePaneExpanded}
                    onSplitWithBrowser={onSplitWithBrowser}
                    onSplitWithRemoteDesktop={onSplitWithRemoteDesktop}
                    onSplitWithMail={onSplitWithMail}
                    onFocusPane={onFocusPane}
                    onDetachBrowserPane={onDetachBrowserPane}
                    onOpenBrowserFullscreen={onOpenBrowserFullscreen}
                    onCloseBrowserSession={onCloseBrowserSession}
                    chatViewAvailable={chatViewAvailable}
                    chatRemoteProject={chatRemoteProject}
                    remoteHostLabel={remoteHostLabel}
                    chatWorkspaceLabel={chatWorkspaceLabel}
                    chatBranchName={chatBranchName}
                    chatPrBadge={chatPrBadge}
                    onOpenChatFile={onOpenChatFile}
                    onOpenChatExternal={onOpenChatExternal}
                    onSetPaneView={onSetPaneView}
                    onSetSessionExecutionMode={onSetSessionExecutionMode}
                    renderChatPane={renderChatPane}
                    agents={agents}
                    defaultAgentId={defaultAgentId}
                    onSplitChat={onSplitChat}
                    onAskBrowserAgent={
                      onAskBrowserAgent
                      ?? (chatViewAvailable && onSplitChat && defaultAskAgent
                        ? handleAskBrowserAgent
                        : undefined)
                    }
                  />
                </div>
              );
            })}
      </TabGroupDropSurface>
    </div>
  );
}

function firstLeafId(node: PaneNode): string {
  let current = node;
  while (current.type === "split") current = current.first;
  return current.leafId;
}

function firstTabGroupId(node: TabGroupLayoutNode | null): string | null {
  if (!node) return null;
  let current = node;
  while (current.type === "split") current = current.first;
  return current.groupId;
}

/** The agents a pane can start beside itself, in a terminal or in chat. */
type PaneAgentProps = Pick<TabGroupViewProps, "agents" | "defaultAgentId" | "onSplitChat">;

type PaneRendererProps = {
  node: PaneNode;
  tab: WorkspaceTab;
  tabLayout: TabPaneLayout;
  tabVisible: boolean;
  /**
   * The leaf this tab has zoomed, if any. The tree is still rendered in full so every pane stays
   * mounted; the branches that do not contain the zoomed leaf are hidden instead of unmounted.
   */
  expandedLeafId?: string | null;
  sessions: Record<string, TerminalSession>;
  workspaceId?: string;
  activityBySessionId?: Record<string, TerminalActivity>;
  groupFocused: boolean;
  browserPanesVisible: boolean;
  onResizeStart: (direction: PaneDirection) => void;
  onResizeEnd: () => void;
  dropFeedbackLeafId: string | null;
  path: string;
  searchLeafId?: string | null;
  onCloseSearch?: () => void;
  onReconnectAgentSession?: (sessionId: string) => void;
  onReconnectSshSession?: (sessionId: string) => Promise<void> | void;
  onReconnectPairedSession?: (sessionId: string) => Promise<void> | void;
  onReconnectLocalSession?: (sessionId: string) => Promise<void> | void;
  onRefreshSessionIdentity?: (sessionId: string, onResult: (result: import("../state/workspaceStore").LocalRecoveryAdmissionResult) => void, targetWorkspaceId?: string, takeover?: boolean) => () => void;
  onOpenNewShell?: (sessionId: string, options?: { startNew?: boolean }) => void;
  /** Restart this pane's process in place, keeping its tab, pane and session id. */
  onRestartPane?: (sessionId: string) => void;
  onBackendSessionUnavailable?: (
    sessionId: string,
    backendSessionId: string,
    reason: string,
    bindingKey?: string | null,
  ) => void;
  onNavigateBrowserTab: (tabId: string, url: string, browserId?: string) => void;
  onReloadBrowserTab: (tabId: string, browserId?: string, options?: BrowserReloadOptions) => void | Promise<void>;
  onSplitPane: (tabId: string, leafId: string, direction: PaneDirection, options?: SplitPaneOptions) => void;
  /** Places a browser surface beside this leaf instead of in its own tab. */
  onSplitWithBrowser?: (tabId: string, leafId: string, direction: PaneDirection) => void;
  /** Places a remote desktop surface beside this leaf instead of in its own tab. */
  onSplitWithRemoteDesktop?: (tabId: string, leafId: string, direction: PaneDirection) => void;
  /** Places the mail client beside this leaf instead of in its own tab. */
  onSplitWithMail?: (tabId: string, leafId: string, direction: PaneDirection) => void;
  onClosePane: (tabId: string, leafId: string) => void;
  onSetRatio: (tabId: string, path: string, ratio: number, options?: { isolated?: boolean; seam?: ResolvedSeam | null }) => void;
  onEqualizePaneRun: (tabId: string, path: string) => void;
  onSwapPanes: (tabId: string, sourceLeafId: string, targetLeafId: string) => void;
  onFocusPane: (tabId: string, leafId: string) => void;
  /** Zoom: make this leaf fill its tab, or restore the split when it is already zoomed. */
  onTogglePaneExpanded?: (tabId: string, leafId: string) => void;
  onDetachBrowserPane?: (browserId: string, tabId: string, leafId: string) => void;
  onOpenBrowserFullscreen?: (browserId: string) => void;
  onCloseBrowserSession?: (browserId: string) => void;
} & PaneChatProps & PaneAgentProps;

function shallowEqualProps<T extends object>(prev: T, next: T, ignored?: keyof T, ignored2?: keyof T): boolean {
  const prevKeys = Object.keys(prev) as Array<keyof T>;
  const nextKeys = Object.keys(next) as Array<keyof T>;
  if (prevKeys.length !== nextKeys.length) return false;
  for (const key of prevKeys) {
    if (key === ignored || key === ignored2) continue;
    if (!Object.is(prev[key], next[key])) return false;
  }
  return true;
}

function branchContainsBrowserLeaf(node: PaneNode, tab: WorkspaceTab, tabLayout: TabPaneLayout): boolean {
  if (node.type === "leaf") {
    const content = tabLayout.contentsByLeafId?.[node.leafId];
    return content ? content.kind === "browser" : tab.kind === "browser";
  }
  return (
    branchContainsBrowserLeaf(node.first, tab, tabLayout) ||
    branchContainsBrowserLeaf(node.second, tab, tabLayout)
  );
}

function leafSessionsAndActivityEqual(
  node: PaneNode,
  tab: WorkspaceTab,
  tabLayout: TabPaneLayout,
  prevSessions: Readonly<Record<string, TerminalSession>>,
  nextSessions: Readonly<Record<string, TerminalSession>>,
  prevActivityBySessionId: Readonly<Record<string, TerminalActivity>> | undefined,
  nextActivityBySessionId: Readonly<Record<string, TerminalActivity>> | undefined,
): boolean {
  if (node.type === "leaf") {
    const defaultSessionId = isTerminalTab(tab) ? tab.sessionId : "";
    const sessionId = tabLayout.sessionIdsByLeafId[node.leafId] ?? defaultSessionId;
    if ((prevSessions[sessionId] ?? FALLBACK_SESSION) !== (nextSessions[sessionId] ?? FALLBACK_SESSION)) {
      return false;
    }
    if (prevActivityBySessionId?.[sessionId] !== nextActivityBySessionId?.[sessionId]) {
      return false;
    }
    return true;
  }
  return (
    leafSessionsAndActivityEqual(
      node.first,
      tab,
      tabLayout,
      prevSessions,
      nextSessions,
      prevActivityBySessionId,
      nextActivityBySessionId,
    ) &&
    leafSessionsAndActivityEqual(
      node.second,
      tab,
      tabLayout,
      prevSessions,
      nextSessions,
      prevActivityBySessionId,
      nextActivityBySessionId,
    )
  );
}

function paneContentEqual(a: PaneContent, b: PaneContent): boolean {
  if (a === b) return true;
  if (a.kind !== b.kind) return false;
  switch (a.kind) {
    case "terminal":
      return b.kind === "terminal" && a.sessionId === b.sessionId;
    case "remoteDesktop":
      return b.kind === "remoteDesktop" && a.hostId === b.hostId;
    case "remoteBrowser":
      return b.kind === "remoteBrowser" && a.hostId === b.hostId && a.browserId === b.browserId;
    case "mail":
      return b.kind === "mail";
    case "dag":
      return b.kind === "dag" && a.runId === b.runId && a.dag?.runId === b.dag?.runId;
    case "file":
      return (
        b.kind === "file" &&
        a.previewId === b.previewId &&
        a.path === b.path &&
        a.backendSessionId === b.backendSessionId &&
        a.line === b.line &&
        a.col === b.col &&
        a.workspaceId === b.workspaceId &&
        a.customLabel === b.customLabel &&
        a.remote === b.remote
      );
    case "browser": {
      if (b.kind !== "browser") return false;
      const ab = a.browser;
      const bb = b.browser;
      return (
        (ab?.browserId ?? a.browserId) === (bb?.browserId ?? b.browserId) &&
        (ab?.url ?? a.url) === (bb?.url ?? b.url) &&
        (ab?.title ?? a.title) === (bb?.title ?? b.title) &&
        (ab?.loading ?? a.loading) === (bb?.loading ?? b.loading) &&
        (ab?.canGoBack ?? a.canGoBack) === (bb?.canGoBack ?? b.canGoBack) &&
        (ab?.canGoForward ?? a.canGoForward) === (bb?.canGoForward ?? b.canGoForward) &&
        (ab?.zoomFactor ?? a.zoomFactor) === (bb?.zoomFactor ?? b.zoomFactor) &&
        (ab?.loadError ?? a.loadError) === (bb?.loadError ?? b.loadError) &&
        (ab?.profileId ?? a.profileId) === (bb?.profileId ?? b.profileId) &&
        (ab?.worktreePath ?? a.worktreePath) === (bb?.worktreePath ?? b.worktreePath) &&
        (ab?.worktreeLabel ?? a.worktreeLabel) === (bb?.worktreeLabel ?? b.worktreeLabel)
      );
    }
  }
}

function arePaneRendererPropsEqual(prev: PaneRendererProps, next: PaneRendererProps): boolean {
  if (prev.expandedLeafId !== next.expandedLeafId) return false;
  if (prev.tabVisible || next.tabVisible) {
    // Both `activityBySessionId` and `sessions` are rebuilt when ANY pane in the workspace updates;
    // compare only this branch's own leaves below unless this branch holds a browser pane (which
    // reads the full `sessions` map for design-feedback targets).
    const ignoreSessions = !branchContainsBrowserLeaf(next.node, next.tab, next.tabLayout);
    if (!shallowEqualProps(prev, next, "activityBySessionId", ignoreSessions ? "sessions" : undefined)) {
      return false;
    }
  } else if (
    prev.node !== next.node ||
    prev.tab !== next.tab ||
    prev.tabLayout !== next.tabLayout ||
    prev.workspaceId !== next.workspaceId ||
    prev.groupFocused !== next.groupFocused ||
    prev.browserPanesVisible !== next.browserPanesVisible ||
    prev.dropFeedbackLeafId !== next.dropFeedbackLeafId ||
    prev.path !== next.path ||
    prev.searchLeafId !== next.searchLeafId ||
    prev.chatViewAvailable !== next.chatViewAvailable ||
    prev.chatRemoteProject !== next.chatRemoteProject ||
    prev.remoteHostLabel !== next.remoteHostLabel ||
    prev.chatWorkspaceLabel !== next.chatWorkspaceLabel ||
    prev.chatBranchName !== next.chatBranchName ||
    prev.chatPrBadge !== next.chatPrBadge ||
    Boolean(prev.onOpenChatFile) !== Boolean(next.onOpenChatFile) ||
    Boolean(prev.onOpenChatExternal) !== Boolean(next.onOpenChatExternal) ||
    Boolean(prev.onCloseSearch) !== Boolean(next.onCloseSearch) ||
    Boolean(prev.renderChatPane) !== Boolean(next.renderChatPane) ||
    Boolean(prev.onSetPaneView) !== Boolean(next.onSetPaneView) ||
    Boolean(prev.onSetSessionExecutionMode) !== Boolean(next.onSetSessionExecutionMode) ||
    prev.agents !== next.agents ||
    prev.defaultAgentId !== next.defaultAgentId ||
    Boolean(prev.onSplitChat) !== Boolean(next.onSplitChat) ||
    Boolean(prev.onReconnectAgentSession) !== Boolean(next.onReconnectAgentSession) ||
    Boolean(prev.onReconnectSshSession) !== Boolean(next.onReconnectSshSession) ||
    Boolean(prev.onReconnectPairedSession) !== Boolean(next.onReconnectPairedSession) ||
    Boolean(prev.onReconnectLocalSession) !== Boolean(next.onReconnectLocalSession) ||
    Boolean(prev.onRefreshSessionIdentity) !== Boolean(next.onRefreshSessionIdentity) ||
    Boolean(prev.onOpenNewShell) !== Boolean(next.onOpenNewShell) ||
    Boolean(prev.onRestartPane) !== Boolean(next.onRestartPane) ||
    Boolean(prev.onBackendSessionUnavailable) !== Boolean(next.onBackendSessionUnavailable) ||
    Boolean(prev.onDetachBrowserPane) !== Boolean(next.onDetachBrowserPane) ||
    Boolean(prev.onOpenBrowserFullscreen) !== Boolean(next.onOpenBrowserFullscreen) ||
    Boolean(prev.onCloseBrowserSession) !== Boolean(next.onCloseBrowserSession)
  ) {
    return false;
  }
  if (prev.sessions === next.sessions && prev.activityBySessionId === next.activityBySessionId) {
    return true;
  }
  return leafSessionsAndActivityEqual(
    next.node,
    next.tab,
    next.tabLayout,
    prev.sessions,
    next.sessions,
    prev.activityBySessionId,
    next.activityBySessionId,
  );
}

// The inner function is not named PaneRenderer on purpose: a function expression's own name is
// bound inside its body, so the recursive branches below would render the unmemoized function and
// re-render every leaf of a split whenever any one of them changed.
const PaneRenderer = React.memo(function PaneBranch(props: PaneRendererProps) {
  const { node, tab, tabLayout, sessions, path, browserPanesVisible, dropFeedbackLeafId, onNavigateBrowserTab, onReloadBrowserTab } = props;
  if (node.type === "leaf") {
    const rawContent = tabLayout.contentsByLeafId?.[node.leafId];
    const defaultSessionId = isTerminalTab(tab) ? tab.sessionId : "";
    const sessionId = tabLayout.sessionIdsByLeafId[node.leafId] ?? defaultSessionId;
    const content = rawContent
      ? toPaneContent(rawContent, sessionId)
      : defaultContentForTab(tab, sessionId);
    const session = sessions[sessionId] ?? FALLBACK_SESSION;
    // A sibling hidden by pane zoom must report itself invisible: its native browser or remote
    // desktop surface is a child view that CSS cannot hide on its own.
    const zoomedElsewhere = props.expandedLeafId != null && props.expandedLeafId !== node.leafId;
    return (
      <PaneLeafView
        leafId={node.leafId}
        view={node.view ?? "terminal"}
        tab={tab}
        content={content}
        session={session}
        sessions={props.sessions}
        workspaceId={props.workspaceId}
        activity={props.activityBySessionId?.[sessionId]}
        isOnlyLeaf={tabLayout.root.type === "leaf"}
        isActive={props.groupFocused && tabLayout.activeLeafId === node.leafId}
        tabVisible={props.tabVisible}
        browserPanesVisible={browserPanesVisible && !zoomedElsewhere}
        hiddenByZoom={zoomedElsewhere}
        dropFeedbackLeafId={dropFeedbackLeafId}
        searchOpen={props.searchLeafId === node.leafId}
        onCloseSearch={props.onCloseSearch}
        onReconnectAgentSession={props.onReconnectAgentSession}
        onReconnectSshSession={props.onReconnectSshSession}
        onReconnectPairedSession={props.onReconnectPairedSession}
        onReconnectLocalSession={props.onReconnectLocalSession}
        onRefreshSessionIdentity={props.onRefreshSessionIdentity}
        onOpenNewShell={props.onOpenNewShell}
        onRestartPane={props.onRestartPane}
        onBackendSessionUnavailable={props.onBackendSessionUnavailable}
        onNavigateBrowserTab={onNavigateBrowserTab}
        onReloadBrowserTab={onReloadBrowserTab}
        onSplitPane={props.onSplitPane}
        onSplitWithBrowser={props.onSplitWithBrowser}
        onSplitWithRemoteDesktop={props.onSplitWithRemoteDesktop}
        onSplitWithMail={props.onSplitWithMail}
        onClosePane={props.onClosePane}
        onFocusPane={props.onFocusPane}
        onTogglePaneExpanded={props.onTogglePaneExpanded}
        isExpanded={props.expandedLeafId === node.leafId}
        onDetachBrowserPane={props.onDetachBrowserPane}
        onOpenBrowserFullscreen={props.onOpenBrowserFullscreen}
        onCloseBrowserSession={props.onCloseBrowserSession}
        chatViewAvailable={props.chatViewAvailable}
        chatRemoteProject={props.chatRemoteProject}
        remoteHostLabel={props.remoteHostLabel}
        chatWorkspaceLabel={props.chatWorkspaceLabel}
        chatBranchName={props.chatBranchName}
        chatPrBadge={props.chatPrBadge}
        onOpenChatFile={props.onOpenChatFile}
        onOpenChatExternal={props.onOpenChatExternal}
        onSetPaneView={props.onSetPaneView}
        onSetSessionExecutionMode={props.onSetSessionExecutionMode}
        renderChatPane={props.renderChatPane}
        agents={props.agents}
        defaultAgentId={props.defaultAgentId}
        onSplitChat={props.onSplitChat}
        onAskBrowserAgent={props.onAskBrowserAgent}
      />
    );
  }

  const isHorizontal = node.direction === "horizontal";
  const ratio = node.ratio ?? 0.5;
  // A zoomed leaf owns the whole split area while its sibling stays mounted: unmounting it would
  // tear down a native surface or a PTY-backed pane for the duration of the toggle.
  const expandedLeafId = props.expandedLeafId ?? null;
  const firstHoldsExpanded = expandedLeafId !== null && containsLeaf(node.first, expandedLeafId);
  const secondHoldsExpanded = expandedLeafId !== null && containsLeaf(node.second, expandedLeafId);
  const zoomed = firstHoldsExpanded || secondHoldsExpanded;
  const hiddenBranch = (hidden: boolean) => (hidden ? { display: "none" as const } : undefined);
  return (
    <div
      className={`relative flex h-full w-full min-h-0 min-w-0 overflow-hidden ${isHorizontal ? "flex-row" : "flex-col"}`}
      data-testid="pane-split"
      data-direction={node.direction}
      data-pane-zoomed={zoomed ? "true" : undefined}
    >
      <div
        className="relative min-h-0 min-w-0 overflow-hidden"
        style={{ flexBasis: zoomed ? "100%" : `${ratio * 100}%`, flexGrow: zoomed ? 1 : 0, flexShrink: 0, ...hiddenBranch(secondHoldsExpanded) }}
        data-pane-zoom-hidden={secondHoldsExpanded ? "true" : undefined}
      >
        <PaneRenderer {...props} node={node.first} path={path ? `${path}.first` : "first"} />
      </div>
      {zoomed ? null : (
        <PaneResizeDivider
          direction={node.direction}
          ratio={ratio}
          ariaLabel="Resize terminal panes"
          onDragStart={() => resolveSeam(tabLayout.root, path)}
          onEqualize={() => props.onEqualizePaneRun(tab.id, path)}
          onResizeStart={props.onResizeStart}
          onResizeEnd={props.onResizeEnd}
          onRatioChange={(newRatio, options) => {
            props.onSetRatio(tab.id, path, newRatio, options);
          }}
        />
      )}
      <div
        className="relative min-h-0 min-w-0 overflow-hidden"
        style={{ flexBasis: zoomed ? "100%" : `${(1 - ratio) * 100}%`, flexGrow: 1, flexShrink: 1, ...hiddenBranch(firstHoldsExpanded) }}
        data-pane-zoom-hidden={firstHoldsExpanded ? "true" : undefined}
      >
        <PaneRenderer {...props} node={node.second} path={path ? `${path}.second` : "second"} />
      </div>
    </div>
  );
}, arePaneRendererPropsEqual);

type PaneLeafViewProps = {
  leafId: string;
  view: PaneView;
  tab: WorkspaceTab;
  content: PaneContent;
  session: TerminalSession;
  sessions: Readonly<Record<string, TerminalSession>>;
  workspaceId?: string;
  activity?: TerminalActivity;
  isOnlyLeaf: boolean;
  isActive: boolean;
  tabVisible: boolean;
  /** True when pane zoom hides this leaf behind a zoomed sibling. */
  hiddenByZoom?: boolean;
  browserPanesVisible: boolean;
  dropFeedbackLeafId: string | null;
  searchOpen?: boolean;
  onCloseSearch?: () => void;
  onReconnectAgentSession?: (sessionId: string) => void;
  onReconnectSshSession?: (sessionId: string) => Promise<void> | void;
  onReconnectPairedSession?: (sessionId: string) => Promise<void> | void;
  onReconnectLocalSession?: (sessionId: string) => Promise<void> | void;
  onRefreshSessionIdentity?: (sessionId: string, onResult: (result: import("../state/workspaceStore").LocalRecoveryAdmissionResult) => void, targetWorkspaceId?: string, takeover?: boolean) => () => void;
  onOpenNewShell?: (sessionId: string, options?: { startNew?: boolean }) => void;
  /** Restart this pane's process in place, keeping its tab, pane and session id. */
  onRestartPane?: (sessionId: string) => void;
  onBackendSessionUnavailable?: (
    sessionId: string,
    backendSessionId: string,
    reason: string,
    bindingKey?: string | null,
  ) => void;
  onNavigateBrowserTab: (tabId: string, url: string, browserId?: string) => void;
  onReloadBrowserTab: (tabId: string, browserId?: string, options?: BrowserReloadOptions) => void | Promise<void>;
  onSplitPane: (tabId: string, leafId: string, direction: PaneDirection, options?: SplitPaneOptions) => void;
  onSplitWithBrowser?: (tabId: string, leafId: string, direction: PaneDirection) => void;
  onSplitWithRemoteDesktop?: (tabId: string, leafId: string, direction: PaneDirection) => void;
  onSplitWithMail?: (tabId: string, leafId: string, direction: PaneDirection) => void;
  onClosePane: (tabId: string, leafId: string) => void;
  onFocusPane: (tabId: string, leafId: string) => void;
  /** Zoom: this leaf fills the tab while its siblings stay mounted and hidden. */
  onTogglePaneExpanded?: (tabId: string, leafId: string) => void;
  /** True when this leaf is the tab's zoomed leaf. */
  isExpanded?: boolean;
  /** Detach-by-default: drop this browser leaf's split reference, keeping the tab in the store. */
  onDetachBrowserPane?: (browserId: string, tabId: string, leafId: string) => void;
  /** Context menu: show this browser's live tab fullscreen in Browser mode. */
  onOpenBrowserFullscreen?: (browserId: string) => void;
  /** Context menu: the explicit destructive close (store tab + backend session). */
  onCloseBrowserSession?: (browserId: string) => void;
} & PaneChatProps & PaneAgentProps;

// Height of the pane drag toolbar (Tailwind h-5).
const PANE_TOOLBAR_PX = 20;
// How long a remote pane shown in chat may stay unbound before it reports that chat did not connect.
const CHAT_BINDING_TIMEOUT_MS = 30_000;

function arePaneLeafPropsEqual(prev: PaneLeafViewProps, next: PaneLeafViewProps): boolean {
  if (prev.tabVisible || next.tabVisible) {
    return shallowEqualProps(prev, next, next.content.kind === "browser" ? undefined : "sessions");
  }
  return (
    prev.leafId === next.leafId &&
    prev.view === next.view &&
    prev.tab === next.tab &&
    paneContentEqual(prev.content, next.content) &&
    prev.session === next.session &&
    prev.workspaceId === next.workspaceId &&
    prev.activity === next.activity &&
    prev.isOnlyLeaf === next.isOnlyLeaf &&
    prev.isActive === next.isActive &&
    prev.isExpanded === next.isExpanded &&
    prev.hiddenByZoom === next.hiddenByZoom &&
    prev.browserPanesVisible === next.browserPanesVisible &&
    prev.dropFeedbackLeafId === next.dropFeedbackLeafId &&
    prev.searchOpen === next.searchOpen &&
    prev.chatViewAvailable === next.chatViewAvailable &&
    prev.chatRemoteProject === next.chatRemoteProject &&
    prev.remoteHostLabel === next.remoteHostLabel &&
    prev.chatWorkspaceLabel === next.chatWorkspaceLabel &&
    prev.chatBranchName === next.chatBranchName &&
    prev.chatPrBadge === next.chatPrBadge &&
    Boolean(prev.onOpenChatFile) === Boolean(next.onOpenChatFile) &&
    Boolean(prev.onOpenChatExternal) === Boolean(next.onOpenChatExternal) &&
    Boolean(prev.onCloseSearch) === Boolean(next.onCloseSearch) &&
    Boolean(prev.renderChatPane) === Boolean(next.renderChatPane) &&
    Boolean(prev.onAskBrowserAgent) === Boolean(next.onAskBrowserAgent) &&
    Boolean(prev.onSetPaneView) === Boolean(next.onSetPaneView) &&
    Boolean(prev.onSetSessionExecutionMode) === Boolean(next.onSetSessionExecutionMode) &&
    prev.agents === next.agents &&
    prev.defaultAgentId === next.defaultAgentId &&
    Boolean(prev.onSplitChat) === Boolean(next.onSplitChat) &&
    Boolean(prev.onReconnectAgentSession) === Boolean(next.onReconnectAgentSession) &&
    Boolean(prev.onReconnectSshSession) === Boolean(next.onReconnectSshSession) &&
    Boolean(prev.onReconnectPairedSession) === Boolean(next.onReconnectPairedSession) &&
    Boolean(prev.onReconnectLocalSession) === Boolean(next.onReconnectLocalSession) &&
    Boolean(prev.onRefreshSessionIdentity) === Boolean(next.onRefreshSessionIdentity) &&
    Boolean(prev.onOpenNewShell) === Boolean(next.onOpenNewShell) &&
    Boolean(prev.onRestartPane) === Boolean(next.onRestartPane) &&
    Boolean(prev.onBackendSessionUnavailable) === Boolean(next.onBackendSessionUnavailable) &&
    Boolean(prev.onDetachBrowserPane) === Boolean(next.onDetachBrowserPane) &&
    Boolean(prev.onTogglePaneExpanded) === Boolean(next.onTogglePaneExpanded) &&
    Boolean(prev.onOpenBrowserFullscreen) === Boolean(next.onOpenBrowserFullscreen) &&
    Boolean(prev.onCloseBrowserSession) === Boolean(next.onCloseBrowserSession)
  );
}

const PaneLeafView = React.memo(function PaneLeafView({
  leafId,
  view,
  tab,
  content,
  session,
  sessions,
  workspaceId,
  activity,
  isOnlyLeaf,
  isActive,
  tabVisible,
  hiddenByZoom = false,
  browserPanesVisible,
  dropFeedbackLeafId,
  searchOpen,
  onCloseSearch,
  onReconnectAgentSession,
  onReconnectSshSession,
  onReconnectPairedSession,
  onReconnectLocalSession,
  onRefreshSessionIdentity,
  onOpenNewShell,
  onRestartPane,
  onBackendSessionUnavailable,
  onNavigateBrowserTab,
  onReloadBrowserTab,
  onSplitPane,
  onSplitWithBrowser,
  onSplitWithRemoteDesktop,
  onSplitWithMail,
  onClosePane,
  onFocusPane,
  onTogglePaneExpanded,
  isExpanded = false,
  onDetachBrowserPane,
  onOpenBrowserFullscreen,
  onCloseBrowserSession,
  chatViewAvailable = false,
  chatRemoteProject = false,
  remoteHostLabel,
  chatWorkspaceLabel,
  chatBranchName,
  chatPrBadge,
  onOpenChatFile,
  onOpenChatExternal,
  onSetPaneView,
  onSetSessionExecutionMode,
  renderChatPane,
  agents,
  defaultAgentId,
  onSplitChat,
  onAskBrowserAgent,
}: PaneLeafViewProps) {
  const [isHoveredTop, setIsHoveredTop] = React.useState(false);
  const broadcastSelection = usePaneBroadcastSelection();
  const broadcastSelected = broadcastSelection.has(leafId);
  const paneMenuAbortRef = React.useRef<AbortController | null>(null);
  React.useEffect(() => () => paneMenuAbortRef.current?.abort(), []);
  const [isFocusedWithin, setIsFocusedWithin] = React.useState(false);
  const advancedFeatures = useAdvancedFeatures();
  // A pointer press focuses the drag handle (browser panes have no terminal focus sink to take
  // it back); Enter/Space typed afterwards belongs to the page, not to a keyboard pane drag.
  const handleFocusedByPointerRef = React.useRef(false);
  const [continuationHeld, setContinuationHeld] = React.useState(false);
  const [restartBusy, setRestartBusy] = React.useState(false);
  const mountedRef = React.useRef(true);
  const restartBusyRef = React.useRef(false);
  const restartAttemptRef = React.useRef(0);
  const sessionRef = React.useRef(session);
  sessionRef.current = session;
  const runRestartRef = React.useRef<() => void>(() => {});
  const restartErrorToastId = session ? `pane-restart-error:${session.id}` : null;
  React.useEffect(() => {
    mountedRef.current = true;
    restartBusyRef.current = false;
    setRestartBusy(false);
    return () => {
      mountedRef.current = false;
      restartAttemptRef.current += 1;
      restartBusyRef.current = false;
      if (restartErrorToastId) toast.dismiss(restartErrorToastId);
    };
  }, [restartErrorToastId]);
  const leafRef = React.useRef<HTMLDivElement | null>(null);
  const focusFrameRef = React.useRef<number | null>(null);
  const focusTimerRef = React.useRef<ReturnType<typeof setTimeout> | null>(null);
  const droppable = useDroppable({
    id: `pane-leaf:${tab.id}:${leafId}`,
    data: { type: "pane-leaf", tabId: tab.id, leafId },
  });
  const draggable = useDraggable({
    id: `pane:${tab.id}:${leafId}`,
    disabled: false,
    data: {
      type: "pane",
      tabId: tab.id,
      sourcePaneId: leafId,
      sourceSessionId: content.kind === "terminal" ? session.id : "",
    },
  });

  const paneBrowserId = content.kind === "browser" ? (content.browser?.browserId ?? content.browserId ?? "") : "";
  /**
   * A browser split's `x` detaches: the callback drops the split reference *and* removes this leaf
   * from the layout, keeping the live tab in the global store. The pane must disappear, so this
   * never returns without a layout change - callers without the callback fall back to closePane.
   */
  const closePaneOrDetachBrowser = () => {
    if (paneBrowserId && onDetachBrowserPane) {
      onDetachBrowserPane(paneBrowserId, tab.id, leafId);
      return;
    }
    onClosePane(tab.id, leafId);
  };

  // Only a terminal pane has a folder and host for the new agent to inherit.
  const agentMenu = React.useMemo(
    () => (content.kind === "terminal"
      ? agentLaunchMenuItems(agents?.filter((agent) => agent.command.trim()), defaultAgentId)
      : []),
    [agents, content.kind, defaultAgentId],
  );
  /** Starts the chosen agent in a split beside this pane, in the same worktree. */
  const runAgentHere = (itemId: string) => {
    const agent = agentMenu.find(({ item }) => item.id === itemId)?.agent;
    if (!agent) return;
    onSplitPane(tab.id, leafId, "horizontal", {
      startup: { kind: "agentLaunch", command: agent.command.trim(), args: splitAgentArgs(agent.args) },
    });
  };
  const openAgentMenu = (anchor: HTMLElement) => {
    paneMenuAbortRef.current?.abort();
    const controller = new AbortController();
    paneMenuAbortRef.current = controller;
    const rect = anchor.getBoundingClientRect();
    void openContextMenu(
      "cmd_native_tab_context_menu",
      agentMenu.map(({ item }) => item),
      { x: rect.left, y: rect.bottom + 4 },
      runAgentHere,
      { signal: controller.signal, ariaLabel: "Run agent here", testId: "pane-agent-menu" },
    ).catch((err: unknown) => console.warn("Could not open pane agent menu", err));
  };

  const openPaneContextMenu = (
    event: React.MouseEvent,
    browserOnly = false,
  ) => {
    event.preventDefault();
    event.stopPropagation();
    paneMenuAbortRef.current?.abort();
    const controller = new AbortController();
    paneMenuAbortRef.current = controller;

    const items: NativeMenuEntry[] = [];
    const actions: Record<string, () => void> = {};

    if (paneBrowserId) {
      items.push({
        kind: "item",
        id: "open-browser-fullscreen",
        label: "Open in Browser Fullscreen",
        enabled: Boolean(onOpenBrowserFullscreen),
      });
      if (!isOnlyLeaf) {
        items.push({
          kind: "item",
          id: "detach-browser-pane",
          label: "Detach From Split",
          enabled: Boolean(onDetachBrowserPane),
        });
      }
      items.push(
        { kind: "separator" },
        {
          kind: "item",
          id: "close-browser-session",
          label: "Close Browser Session",
          enabled: Boolean(onCloseBrowserSession),
          destructive: true,
        },
      );
      actions["open-browser-fullscreen"] = () => onOpenBrowserFullscreen?.(paneBrowserId);
      actions["detach-browser-pane"] = () => onDetachBrowserPane?.(paneBrowserId, tab.id, leafId);
      actions["close-browser-session"] = () => onCloseBrowserSession?.(paneBrowserId);
    }

    if (!browserOnly) {
      if (paneBrowserId) items.push({ kind: "separator" });
      if (agentMenu.length > 0) {
        items.push(
          { kind: "submenu", label: "Run Agent Here", items: agentMenu.map(({ item }) => item) },
          { kind: "separator" },
        );
        for (const { item } of agentMenu) actions[item.id] = () => runAgentHere(item.id);
      }
      if (content.kind === "terminal") {
        items.push({ kind: "item", id: "copy-debug-info", label: "Copy Debug Info", icon: "info" });
        actions["copy-debug-info"] = () => {
          const debugInfo = formatPaneDebugInfo(leafId, session);
          void copyTextToClipboard(debugInfo).then((ok) => {
            if (!ok) console.warn("Could not copy pane debug info to clipboard");
          });
        };
      }
      if (showViewToggle) {
        items.push({ kind: "item", id: "toggle-view", label: chatShown ? "Show Terminal" : "Show Chat" });
        actions["toggle-view"] = toggleView;
      }
      if (content.kind === "terminal" && session) {
        items.push({
          kind: "item",
          id: "toggle-broadcast",
          label: "Broadcast Input",
          checked: broadcastSelected,
        });
        actions["toggle-broadcast"] = () => paneBroadcastStore.toggle(leafId);
      }
      if (content.kind === "terminal" && onRestartPane && session) {
        items.push({
          kind: "item",
          id: "restart-pane",
          label: "Restart Pane",
          enabled: !restartBusy,
          icon: "refresh",
        });
        actions["restart-pane"] = runRestart;
      }
      items.push({ kind: "separator" });
      if (onTogglePaneExpanded && !isOnlyLeaf) {
        items.push({
          kind: "item",
          id: "toggle-expand",
          label: isExpanded ? "Restore Split View" : "Maximize Pane",
        });
        actions["toggle-expand"] = () => onTogglePaneExpanded(tab.id, leafId);
      }
      items.push(
        { kind: "item", id: "split-right", label: "Split Pane Right" },
        { kind: "item", id: "split-down", label: "Split Pane Down" },
      );
      actions["split-right"] = () => onSplitPane(tab.id, leafId, "horizontal");
      actions["split-down"] = () => onSplitPane(tab.id, leafId, "vertical");
      if (advancedFeatures && onSplitWithBrowser) {
        items.push({ kind: "item", id: "split-browser", label: "Split With Browser" });
        actions["split-browser"] = () => onSplitWithBrowser(tab.id, leafId, "horizontal");
      }
      if (onSplitWithRemoteDesktop) {
        items.push({ kind: "item", id: "split-rd", label: "Split With Remote Desktop" });
        actions["split-rd"] = () => onSplitWithRemoteDesktop(tab.id, leafId, "horizontal");
      }
      if (onSplitWithMail) {
        items.push({ kind: "item", id: "split-mail", label: "Split With Mail" });
        actions["split-mail"] = () => onSplitWithMail(tab.id, leafId, "horizontal");
      }
      if (!isOnlyLeaf && !paneBrowserId) {
        items.push(
          { kind: "separator" },
          { kind: "item", id: "close-pane", label: "Close Split View", destructive: true },
        );
        actions["close-pane"] = closePaneOrDetachBrowser;
      }
    }

    void openContextMenu(
      "cmd_native_tab_context_menu",
      items,
      { x: event.clientX, y: event.clientY },
      (id) => actions[id]?.(),
      {
        signal: controller.signal,
        ariaLabel: paneBrowserId ? "Browser pane actions" : "Pane actions",
        testId: paneBrowserId ? "pane-browser-menu" : "pane-context-menu",
        nativeYield: paneBrowserId ? "force" : "rect",
      },
    ).catch((err: unknown) => console.warn("Could not open pane context menu", err));
  };

  React.useEffect(() => {
    return () => {
      if (focusFrameRef.current !== null) cancelAnimationFrame(focusFrameRef.current);
      if (focusTimerRef.current !== null) clearTimeout(focusTimerRef.current);
    };
  }, []);

  const focusPaneInput = React.useCallback(() => {
    onFocusPane(tab.id, leafId);
    if (view === "chat") return;
    const focusSink = () => {
      const sink = leafRef.current?.querySelector<HTMLTextAreaElement>(
        'textarea[data-testid="native-terminal-focus-sink"]',
      );
      sink?.focus({ preventScroll: true });
    };
    focusSink();
    if (focusFrameRef.current !== null) cancelAnimationFrame(focusFrameRef.current);
    focusFrameRef.current = requestAnimationFrame(() => {
      focusFrameRef.current = null;
      focusSink();
    });
    if (focusTimerRef.current !== null) clearTimeout(focusTimerRef.current);
    focusTimerRef.current = setTimeout(() => {
      focusTimerRef.current = null;
      focusSink();
    }, 40);
  }, [leafId, onFocusPane, tab.id, view]);

  // Drop feedback blocks interaction only in the targeted pane. The visibility
  // policy keeps macOS surfaces below the DOM feedback and yields on other platforms.
  const showsDropFeedback = dropFeedbackLeafId === leafId;
  const attentionFrameEnabled = useAttentionFrameEnabled();
  const group = activity ? groupOf(activity) : null;
  // `activity.state` is only this device's own reading. The daemon's report is laid beside it, so a
  // paired pane whose turn just started still reads "done" there until its screen is parsed.
  const turnState = group === "working" ? "working"
    : group === "unread" && activity?.state === "working" ? "done"
      : activity?.state ?? null;
  const needsAttention = attentionFrameEnabled && (group === "needsYou" || group === "unread");
  const flashSessionId = content.kind === "terminal" ? session.id : null;
  const flashToken = usePaneFlashToken(flashSessionId);
  // Every non-terminal pane (mail, remote desktop/browser, DAG) draws its own top controls,
  // so keep the pane toolbar as a permanent strip above it instead of an overlay.
  // Browser and file panes merge the pane drag handle and pane controls into their single
  // unified top header instead of stacking a separate 20px strip above their own toolbar.
  const usesUnifiedPaneHeader = content.kind === "browser" || content.kind === "file";
  const terminalForwardSessionKeys = React.useMemo(() => {
    if (content.kind !== "terminal" || !session) return [];
    const keys = [session.id];
    if (session.backendSessionId && session.backendSessionId !== session.id) {
      keys.push(session.backendSessionId);
    }
    return keys;
  }, [content.kind, session]);
  const visibleLocalhostForwards = usePaneLocalhostForwards(leafId, terminalForwardSessionKeys);
  const hasPermanentToolbar =
    (content.kind !== "terminal" && !usesUnifiedPaneHeader) ||
    (content.kind === "terminal" && visibleLocalhostForwards.length > 0);
  const toolbarInset = hasPermanentToolbar ? PANE_TOOLBAR_PX : 0;
  const continuation = content.kind === "terminal"
    ? getContinuationAffordance(session, {
        sessions,
        activityState: turnState ?? undefined,
        terminalContinueV1: isRemoteWorkspaceId(session.workspaceId) || isPairedWorkspaceId(session.workspaceId)
          ? undefined
          : true,
      })
    : null;
  const runRestart = () => {
    const currentSession = sessionRef.current;
    if (!onRestartPane || !currentSession || restartBusyRef.current) return;
    const attempt = ++restartAttemptRef.current;
    restartBusyRef.current = true;
    setRestartBusy(true);
    const toastId = `pane-restart-error:${currentSession.id}`;
    toast.dismiss(toastId);
    void Promise.resolve(onRestartPane(currentSession.id)).then(
      () => {
        toast.dismiss(toastId);
      },
      (error: unknown) => {
        // Ignore rejections after unmount, after the leaf swapped to another session, or once
        // the pane no longer owns a live process (failed starts show in the pane's status bar).
        if (
          !mountedRef.current ||
          restartAttemptRef.current !== attempt ||
          sessionRef.current?.id !== currentSession.id ||
          sessionRef.current?.backendSessionId === null
        ) {
          return;
        }
        // The pane keeps its original process: surface the failure as a toast with Retry instead
        // of closing the pane or overlaying a top strip.
        const { text, detail } = plainError(
          error,
          "Couldn't restart the terminal.",
        );
        toast.error(text, {
          id: toastId,
          duration: Infinity,
          action: {
            label: "Retry",
            onClick: () => runRestartRef.current(),
          },
          ...(detail
            ? {
                cancel: {
                  label: "Copy details",
                  onClick: () => void copyTextToClipboard(detail),
                },
              }
            : {}),
        });
      },
    ).finally(() => {
      if (restartAttemptRef.current !== attempt) return;
      restartBusyRef.current = false;
      if (mountedRef.current) setRestartBusy(false);
    });
  };
  runRestartRef.current = runRestart;

  const continueInNewPane = (mode: AgentContinueMode) => {
    if (!continuation || continuationHeld) return;
    const startup = continuation.startup(mode);
    if (!startup || continuationUnknownHeld(startup)) {
      setContinuationHeld(true);
      return;
    }
    const pending = onSplitPane(tab.id, leafId, "horizontal", { startup });
    void Promise.resolve(pending).then(
      () => {
        if (continuationUnknownHeld(startup)) setContinuationHeld(true);
      },
      (error: unknown) => {
        if (continuationOutcomeUnknown(error) || continuationUnknownHeld(startup)) setContinuationHeld(true);
      },
    );
  };

  // The terminal stays mounted under the chat view so its PTY binding and scrollback survive a toggle.
  // In a remote project only a daemon-proxied pane serves chat. A pane not bound yet (new or
  // reconnecting) waits for its binding; one bound some other way never will (`chatBindingOf`).
  const chatBinding: ChatBinding = content.kind !== "terminal" ? "capable" : chatBindingOf(chatRemoteProject, session);
  const chatWanted = view === "chat" && content.kind === "terminal" && Boolean(renderChatPane);
  const chatShown = chatWanted && chatBinding === "capable";
  const awaitingChatBinding = chatWanted && (chatBinding === "connecting" || chatBinding === "failed");
  const [chatBindingTimedOut, setChatBindingTimedOut] = React.useState(false);
  const [chatBindingAttempt, setChatBindingAttempt] = React.useState(0);
  React.useEffect(() => {
    if (!awaitingChatBinding) return;
    const timer = setTimeout(() => setChatBindingTimedOut(true), CHAT_BINDING_TIMEOUT_MS);
    return () => {
      clearTimeout(timer);
      setChatBindingTimedOut(false);
    };
  }, [awaitingChatBinding, chatBindingAttempt]);
  const chatSpawnFailed = awaitingChatBinding && chatBinding === "failed";
  const chatBindingFailed = chatSpawnFailed || (awaitingChatBinding && chatBindingTimedOut);
  const paneIsAgent = content.kind === "terminal" &&
    isChatSupportedAgent(session?.agentType ?? activity?.agentType);
  // The pane toolbar holds the only chat/terminal switch. Leaving chat is always offered.
  const showViewToggle = Boolean(onSetPaneView && renderChatPane) && content.kind === "terminal" &&
    (chatShown || (chatBinding === "capable" && chatViewAvailable && paneIsAgent));
  const toggleView = () => onSetPaneView?.(tab.id, leafId, chatShown ? "terminal" : "chat");
  const chatAgentType = session?.agentType ?? activity?.agentType;
  const chatHarnesses = React.useMemo<ComposerHarnessChoices | undefined>(() => {
    if (!onSplitChat) return undefined;
    const others = chatSupportedAgents(
      (agents ?? []).filter((agent) => agent.enabled !== false && agent.available !== false),
    ).filter((agent) => agent.name !== chatAgentType);
    return {
      others: others.map((agent) => ({ id: agent.name, label: agentDisplayNameForType(agent.name) ?? agent.name })),
      onOpen: (id) => {
        const agent = others.find((candidate) => candidate.name === id);
        if (agent) onSplitChat(tab.id, "horizontal", agent);
      },
    };
  }, [agents, chatAgentType, onSplitChat, tab.id]);
  const chatHost = remoteHostLabel || "the remote machine";
  const noticeBinding = chatBinding === "legacy" ? "legacy" : chatBindingFailed ? "failed" : "connecting";
  const chatNotice = !chatWanted || chatShown ? null : chatBindingNotice(noticeBinding, chatHost);

  // A remote pane that still owns its target reattaches it; one whose backend is gone (standby)
  // recovers like a local pane: resume the agent or open a new shell.
  const isAgentPane = Boolean(
    session?.agentType ||
    session?.providerSession ||
    activity?.isAgent ||
    activity?.agentType
  );
  const remoteTargetOwned = Boolean(session && session.backendSessionId !== null &&
    !isStandbyBackendSessionId(session.backendSessionId));
  const isPairedPane = Boolean(session && isPairedWorkspaceId(session.workspaceId));
  const isRemotePane = Boolean(session && (isRemoteWorkspaceId(session.workspaceId) || isPairedWorkspaceId(session.workspaceId)));
  // A paired pane recovers through its machine's daemon, never through the SSH helper.
  const onReconnect = isPairedPane && remoteTargetOwned
    ? (onReconnectPairedSession ?? onReconnectAgentSession)
    : isRemotePane && remoteTargetOwned
    ? (onReconnectSshSession ?? onReconnectAgentSession)
    : isAgentPane
      ? onReconnectAgentSession
      : isRemotePane
        ? onOpenNewShell
        : (onReconnectLocalSession ?? onOpenNewShell);
  // Runs on a timer, so only the handlers that look for the pane's own session: the others start one.
  const onAutoReconnect = isPairedPane || isRemotePane
    ? remoteTargetOwned ? (isPairedPane ? onReconnectPairedSession : onReconnectSshSession) : undefined
    : onReconnectLocalSession;
  const retryChatBinding = () => {
    // Only a pane whose spawn or reconnect failed is restarted; a slow one just gets a new wait.
    if (chatSpawnFailed && session) void onReconnect?.(session.id);
    setChatBindingTimedOut(false);
    setChatBindingAttempt((attempt) => attempt + 1);
  };

  const paneContextCallbacksRef = React.useRef({
    onSplitPane,
    onTogglePaneExpanded,
    runAgentHere,
    runRestart,
    closePaneOrDetachBrowser,
    session,
  });
  paneContextCallbacksRef.current = {
    onSplitPane,
    onTogglePaneExpanded,
    runAgentHere,
    runRestart,
    closePaneOrDetachBrowser,
    session,
  };
  const hasToggleExpanded = Boolean(onTogglePaneExpanded);
  const hasRestartPane = Boolean(onRestartPane);
  const terminalPaneContextActions = React.useMemo(
    () => ({
      onSplitRight: () => paneContextCallbacksRef.current.onSplitPane(tab.id, leafId, "horizontal"),
      onSplitDown: () => paneContextCallbacksRef.current.onSplitPane(tab.id, leafId, "vertical"),
      runAgentItems: agentMenu.map(({ item }) => item),
      onRunAgent: (itemId: string) => paneContextCallbacksRef.current.runAgentHere(itemId),
      broadcastActive: broadcastSelected,
      onToggleBroadcast: () => paneBroadcastStore.toggle(leafId),
      isExpanded,
      canExpand: hasToggleExpanded && !isOnlyLeaf,
      onToggleExpanded: hasToggleExpanded
        ? () => paneContextCallbacksRef.current.onTogglePaneExpanded?.(tab.id, leafId)
        : undefined,
      onRestartPane: hasRestartPane ? () => paneContextCallbacksRef.current.runRestart() : undefined,
      restartBusy,
      onCopyDebugInfo: () => {
        const debugInfo = formatPaneDebugInfo(leafId, paneContextCallbacksRef.current.session);
        void copyTextToClipboard(debugInfo).then((ok) => {
          if (!ok) console.warn("Could not copy pane debug info to clipboard");
        });
      },
      canClosePane: !isOnlyLeaf,
      onClosePane: !isOnlyLeaf ? () => paneContextCallbacksRef.current.closePaneOrDetachBrowser() : undefined,
    }),
    [agentMenu, broadcastSelected, hasRestartPane, hasToggleExpanded, isExpanded, isOnlyLeaf, leafId, restartBusy, tab.id],
  );

  return (
    <NativeTerminalVisibilityProvider visible={tabVisible && !hiddenByZoom} occluded={showsDropFeedback}>
    <div
      ref={(node) => {
        droppable.setNodeRef(node);
        leafRef.current = node;
      }}
      className={`relative flex h-full w-full min-h-0 min-w-0 flex-col overflow-hidden bg-terminal ${
        droppable.isOver ? "ring-2 ring-primary/80 ring-inset" : ""} ${isOnlyLeaf ? "" : `border ${isActive ? "border-primary/60" : "border-transparent"}`}`}
      data-testid="pane-leaf"
      data-pane-focused={!isOnlyLeaf && isActive ? "true" : undefined}
      data-shortcut-scope-active={isActive && !showsDropFeedback}
      data-leaf-id={leafId}
      data-tab-id={tab.id}
      data-dnd-type="pane-leaf"
      onPointerDown={(event) => {
        if (event.button > 2) return;
        // React portals bubble through this pane without belonging to its DOM surface.
        if (!event.currentTarget.contains(event.target as Node)) return;
        if (isInteractiveTarget(event.target as HTMLElement | null)) return;
        // The terminal takes keyboard focus on a middle or right press too, so shortcuts and menu
        // commands must target this pane. It focuses its own input; the delayed refocus of a left
        // click would pull focus back out of the context menu.
        if (event.button === 0) focusPaneInput();
        else onFocusPane(tab.id, leafId);
      }}
      onClick={(event) => {
        if (!event.currentTarget.contains(event.target as Node)) return;
        if (isInteractiveTarget(event.target as HTMLElement | null)) return;
        focusPaneInput();
      }}
      onMouseMove={(event) => {
        const rect = event.currentTarget.getBoundingClientRect();
        const relativeY = event.clientY - rect.top;
        if (relativeY >= 0 && relativeY <= 20) {
          if (!isHoveredTop) setIsHoveredTop(true);
        } else {
          if (isHoveredTop) setIsHoveredTop(false);
        }
      }}
      onMouseLeave={() => {
        setIsHoveredTop(false);
      }}
    >
      <PaneEdgeDropZones tabId={tab.id} leafId={leafId} />
      {flashToken !== null && flashSessionId ? (
        <div
          key={flashToken}
          data-testid="pane-inbox-flash"
          aria-hidden="true"
          className="pane-inbox-flash pointer-events-none absolute inset-0 z-20"
          onAnimationEnd={() => clearPaneFlash(flashSessionId, flashToken)}
        />
      ) : null}
      {needsAttention ? (
        <>
          <div
            data-testid="attention-frame-bottom"
            className="pointer-events-none absolute inset-x-0 bottom-0 z-10 h-[2px]"
            style={{
              backgroundColor: "rgba(253, 230, 138, 0.95)",
              boxShadow: "0 0 8px rgba(253, 230, 138, 0.35)",
            }}
          />
          <div
            data-testid="attention-frame-corner-left"
            className="pointer-events-none absolute bottom-0 left-0 z-10 h-5 w-[2px]"
            style={{
              backgroundColor: "rgba(253, 230, 138, 0.95)",
              boxShadow: "0 0 8px rgba(253, 230, 138, 0.35)",
            }}
          />
          <div
            data-testid="attention-frame-corner-right"
            className="pointer-events-none absolute bottom-0 right-0 z-10 h-5 w-[2px]"
            style={{
              backgroundColor: "rgba(253, 230, 138, 0.95)",
              boxShadow: "0 0 8px rgba(253, 230, 138, 0.35)",
            }}
          />
        </>
      ) : null}
      {!usesUnifiedPaneHeader ? (
        <>
          <div
            className="absolute inset-x-0 top-0 z-20 h-5 pointer-events-none"
            data-testid="pane-toolbar-hotspot"
            onMouseEnter={() => setIsHoveredTop(true)}
            onMouseLeave={(event) => {
              const related = event.relatedTarget;
              if (!(related instanceof Element) || !related.closest('[data-testid="pane-toolbar"]')) setIsHoveredTop(false);
            }}
          />

          <div
            ref={draggable.setNodeRef}
            {...draggable.attributes}
            {...draggable.listeners}
            className={`absolute inset-x-0 top-0 z-30 flex h-5 items-center justify-between overflow-visible border-b border-border/30 bg-background/85 px-2 text-[11px] text-muted-foreground transition-opacity duration-150 select-none cursor-grab touch-none active:cursor-grabbing ${
              hasPermanentToolbar || isHoveredTop || isFocusedWithin
                ? "pointer-events-auto opacity-100"
                : "pointer-events-none opacity-0"} ${draggable.isDragging ? "opacity-30" : ""}`}
            data-testid="pane-toolbar"
            data-dnd-type="pane"
            onPointerDown={(event) => {
              if (event.button !== 0) return;
              if (isInteractiveTarget(event.target as HTMLElement | null)) return;
              handleFocusedByPointerRef.current = true;
              focusPaneInput();
              draggable.listeners?.onPointerDown?.(event);
            }}
            onKeyDown={(event) => {
              if (event.target !== event.currentTarget || isInteractiveTarget(event.target as HTMLElement | null)) {
                return;
              }
              const isActivationKey =
                event.key === "Enter" || event.key === " " || event.code === "Enter" || event.code === "Space";
              if (handleFocusedByPointerRef.current && isActivationKey) return;
              draggable.listeners?.onKeyDown?.(event);
            }}
            onClick={(event) => {
              if (isInteractiveTarget(event.target as HTMLElement | null)) return;
              focusPaneInput();
            }}
            onContextMenu={(event) => openPaneContextMenu(event, false)}
            onMouseEnter={() => setIsHoveredTop(true)}
            onMouseLeave={() => setIsHoveredTop(false)}
            onFocusCapture={() => setIsFocusedWithin(true)}
            onBlurCapture={(event) => {
              if (event.target === event.currentTarget) handleFocusedByPointerRef.current = false;
              const nextTarget = event.relatedTarget;
              if (!(nextTarget instanceof Element) || !event.currentTarget.contains(nextTarget)) {
                setIsFocusedWithin(false);
              }
            }}
          >
          <div className="flex min-w-0 items-center gap-0.5">
          {content.kind === "terminal" ? (
            <IconButton
              label="Copy Debug Info"
              size="sm"
              className="size-5 rounded p-0 text-muted-foreground/70 hover:bg-accent/60 hover:text-foreground"
              onPointerDown={(event) => event.stopPropagation()}
              onClick={(event) => {
                event.stopPropagation();
                const debugInfo = formatPaneDebugInfo(leafId, session);
                void copyTextToClipboard(debugInfo).then((ok) => {
                  if (!ok) console.warn("Could not copy pane debug info to clipboard");
                });
              }}
            >
              <Copy className="size-3" />
            </IconButton>
          ) : null}
          {showViewToggle ? (
            <IconButton
              label={chatShown ? "Show terminal" : "Show chat"}
              data-testid="pane-view-toggle"
              data-pane-view={chatShown ? "chat" : "terminal"}
              size="sm"
              className="size-5 rounded p-0 text-muted-foreground/70 hover:bg-accent/60 hover:text-foreground"
              onPointerDown={(event) => event.stopPropagation()}
              onClick={(event) => {
                event.stopPropagation();
                toggleView();
              }}
            >
              {chatShown ? <SquareTerminal className="size-3" /> : <MessageSquare className="size-3" />}
            </IconButton>
          ) : null}
          {content.kind === "terminal" && session ? (
            <IconButton
              label={broadcastSelected ? "Stop broadcasting to this pane" : "Broadcast input to this pane"}
              data-testid="pane-broadcast-toggle"
              aria-pressed={broadcastSelected}
              size="sm"
              className={`size-5 rounded p-0 hover:bg-accent/60 hover:text-foreground ${broadcastSelected ? "text-primary" : "text-muted-foreground/70"}`}
              onPointerDown={(event) => event.stopPropagation()}
              onClick={(event) => {
                event.stopPropagation();
                paneBroadcastStore.toggle(leafId);
              }}
            >
              <Radio className="size-3" />
            </IconButton>
          ) : null}
          {content.kind === "terminal" && onRestartPane && session ? (
            <IconButton
              label="Restart terminal pane"
              data-testid="pane-restart"
              data-shortcut={tab.kind === "terminal" || tab.kind === undefined ? "terminal.restart" : undefined}
              disabled={restartBusy}
              size="sm"
              className="size-5 rounded p-0 text-muted-foreground/70 hover:bg-accent/60 hover:text-foreground"
              onPointerDown={(event) => event.stopPropagation()}
              onClick={(event) => {
                event.stopPropagation();
                runRestart();
              }}
            >
              <RotateCcw className="size-3" />
            </IconButton>
          ) : null}
          {content.kind === "terminal" && visibleLocalhostForwards.length > 0 ? (
            <RemoteLocalhostForwardChips
              forwards={visibleLocalhostForwards}
              onOpenUrl={(forward) => {
                void openForwardedUrlInSplitBrowser({
                  url: forward.localUrl,
                  tabId: tab.id,
                  leafId,
                }).catch((error: unknown) => {
                  toast.error(plainError(error, "Could not open forwarded URL in browser.").text);
                });
              }}
              onStop={async (forward) => {
                try {
                  await stopAndClearRemoteLocalhostForward(forward);
                } catch (error) {
                  toast.error(plainError(error, "Could not stop port forward.").text);
                }
              }}
              onDismiss={(forwardId) => remoteLocalhostForwardStore.dismiss(leafId, forwardId)}
            />
          ) : null}
        </div>
        <div className="ml-auto flex shrink-0 items-center gap-0.5">
          {agentMenu.length > 0 ? (
            <IconButton
              label="Run agent here"
              data-testid="pane-run-agent"
              aria-haspopup="menu"
              size="sm"
              className="size-5 rounded p-0 text-muted-foreground/70 hover:bg-accent/60 hover:text-foreground"
              onPointerDown={(event) => event.stopPropagation()}
              onClick={(event) => {
                event.stopPropagation();
                openAgentMenu(event.currentTarget);
              }}
            >
              <Bot className="size-3" />
            </IconButton>
          ) : null}
          {onTogglePaneExpanded && !isOnlyLeaf ? (
            <IconButton
              label={isExpanded ? "Restore split view" : "Maximize pane"}
              data-testid="pane-toggle-expanded"
              data-pane-expanded={isExpanded ? "true" : undefined}
              size="sm"
              className="size-5 rounded p-0 text-muted-foreground/70 hover:bg-accent/60 hover:text-foreground"
              onPointerDown={(event) => event.stopPropagation()}
              onClick={(event) => {
                event.stopPropagation();
                onTogglePaneExpanded(tab.id, leafId);
              }}
            >
              {isExpanded ? <Minimize2 className="size-3" /> : <Maximize2 className="size-3" />}
            </IconButton>
          ) : null}
          <ContinueInNewPaneButtons
            modes={continuation?.availableModes}
            onContinue={continueInNewPane}
            held={continuationHeld}
            compact
          />
          <IconButton
            label="Split pane right"
            data-shortcut={tab.kind === "terminal" || tab.kind === undefined ? "terminal.splitRight" : undefined}
            size="sm"
            className="size-5 rounded p-0 text-muted-foreground/70 hover:bg-accent/60 hover:text-foreground"
            onPointerDown={(event) => event.stopPropagation()}
            onClick={(event) => {
              event.stopPropagation();
              onSplitPane(tab.id, leafId, "horizontal");
            }}
          >
            <Columns2 className="size-3" />
          </IconButton>
          <IconButton
            label="Split pane down"
            data-shortcut={tab.kind === "terminal" || tab.kind === undefined ? "terminal.splitDown" : undefined}
            size="sm"
            className="size-5 rounded p-0 text-muted-foreground/70 hover:bg-accent/60 hover:text-foreground"
            onPointerDown={(event) => event.stopPropagation()}
            onClick={(event) => {
              event.stopPropagation();
              onSplitPane(tab.id, leafId, "vertical");
            }}
          >
            <Rows2 className="size-3" />
          </IconButton>
          {advancedFeatures && onSplitWithBrowser ? (
            <IconButton
              label="Split pane right with browser"
              data-testid="pane-split-browser"
              size="sm"
              className="size-5 rounded p-0 text-muted-foreground/70 hover:bg-accent/60 hover:text-foreground"
              onPointerDown={(event) => event.stopPropagation()}
              onClick={(event) => {
                event.stopPropagation();
                onSplitWithBrowser(tab.id, leafId, "horizontal");
              }}
            >
              <Globe className="size-3" />
            </IconButton>
          ) : null}
          {onSplitWithRemoteDesktop ? (
            <IconButton
              label="Split pane right with remote desktop"
              data-testid="pane-split-remote-desktop"
              size="sm"
              className="size-5 rounded p-0 text-muted-foreground/70 hover:bg-accent/60 hover:text-foreground"
              onPointerDown={(event) => event.stopPropagation()}
              onClick={(event) => {
                event.stopPropagation();
                onSplitWithRemoteDesktop(tab.id, leafId, "horizontal");
              }}
            >
              <Monitor className="size-3" />
            </IconButton>
          ) : null}
          {onSplitWithMail ? (
            <IconButton
              label="Split pane right with mail"
              data-testid="pane-split-mail"
              size="sm"
              className="size-5 rounded p-0 text-muted-foreground/70 hover:bg-accent/60 hover:text-foreground"
              onPointerDown={(event) => event.stopPropagation()}
              onClick={(event) => {
                event.stopPropagation();
                onSplitWithMail(tab.id, leafId, "horizontal");
              }}
            >
              <Mail className="size-3" />
            </IconButton>
          ) : null}
          {!isOnlyLeaf ? (
            <IconButton
              label={paneBrowserId ? "Detach browser pane" : "Close split view"}
              data-testid={paneBrowserId ? "pane-browser-detach" : undefined}
              data-shortcut={tab.kind === "terminal" || tab.kind === undefined ? "terminal.unsplit tab.close" : "tab.close"}
              size="sm"
              className="size-5 rounded p-0 text-muted-foreground/70 hover:bg-accent/60 hover:text-foreground"
              onPointerDown={(event) => event.stopPropagation()}
              onClick={(event) => {
                event.stopPropagation();
                closePaneOrDetachBrowser();
              }}
              onContextMenu={(event) => {
                if (!paneBrowserId) return;
                openPaneContextMenu(event, true);
              }}
            >
              <X className="size-3" />
            </IconButton>
          ) : null}
        </div>
      </div>
        </>
      ) : null}

      {/* Non-terminal panes keep their own controls at the top; clear the h-5 toolbar strip off them. */}
      <div
        className={`relative box-border h-full w-full min-h-0 flex-1 overflow-hidden ${hasPermanentToolbar ? "pt-5" : ""}`}
        style={toolbarInset > 0 ? { paddingTop: toolbarInset } : undefined}
        data-testid="pane-content"
        data-pane-content-kind={content.kind}
        data-pane-toolbar-inset={toolbarInset}
      >
        {(() => {
          switch (content.kind) {
            case "terminal": {
              return (
                <>
                  <div
                    className={`h-full w-full min-h-0 ${chatShown ? "invisible" : ""}`}
                    data-testid="pane-terminal-layer"
                    aria-hidden={chatShown || undefined}
                  >
                    <NativeTerminalVisibilityProvider visible={tabVisible && !chatShown} occluded={showsDropFeedback}>
                      <TerminalPane
                        session={session}
                        sessions={sessions}
                        active={isActive}
                        inputActive={isActive && !chatShown}
                        activity={activity}
                        needsAttention={needsAttention || flashToken !== null}
                        searchOpen={searchOpen && !chatShown}
                        onCloseSearch={onCloseSearch}
                        onReconnect={onReconnect}
                        onAutoReconnect={onAutoReconnect}
                        onRefreshSessionIdentity={onRefreshSessionIdentity}
                        onOpenNewShell={onOpenNewShell}
                        onBackendSessionUnavailable={onBackendSessionUnavailable}
                        continuationModes={continuation?.availableModes}
                        onContinueInNewPane={continueInNewPane}
                        continuationHeld={continuationHeld}
                        paneContextActions={terminalPaneContextActions}
                      />
                    </NativeTerminalVisibilityProvider>
                  </div>
                  {chatNotice ? (
                    <div
                      data-testid="pane-chat-notice"
                      data-chat-binding={noticeBinding}
                      role="status"
                      className="absolute inset-x-0 top-5 z-20 flex items-center gap-2 border-b border-border/60 bg-muted/90 px-2 py-1 text-[11px] text-muted-foreground"
                    >
                      <span className="min-w-0 flex-1 truncate">{chatNotice}</span>
                      {chatBindingFailed ? (
                        <button type="button" className="rounded px-1.5 py-0.5 underline hover:bg-accent/60" onClick={retryChatBinding}>
                          Retry
                        </button>
                      ) : null}
                      <button
                        type="button"
                        className="rounded px-1.5 py-0.5 hover:bg-accent/60"
                        onClick={() => onSetPaneView?.(tab.id, leafId, "terminal")}
                      >
                        View terminal
                      </button>
                    </div>
                  ) : null}
                  {chatShown && renderChatPane ? (
                    <div className="absolute inset-0 z-10 bg-terminal" data-testid="pane-chat-layer">
                      {renderChatPane({
                        tabId: tab.id,
                        leafId,
                        session,
                        agentType: session.agentType ?? activity?.agentType,
                        activityState: turnState,
                        active: isActive,
                        visible: tabVisible,
                        onShowTerminal: () => onSetPaneView?.(tab.id, leafId, "terminal"),
                        onRestartPane: onRestartPane ? runRestart : undefined,
                        title: tab.label,
                        workspaceLabel: chatWorkspaceLabel,
                        branchName: chatBranchName,
                        prBadge: chatPrBadge,
                        onOpenFile: onOpenChatFile ? (path, line) => onOpenChatFile(session, leafId, path, line) : undefined,
                        onOpenExternal: onOpenChatExternal ? (url, meta) => onOpenChatExternal(session, url, meta) : undefined,
                        continuationOffers: continuation?.modes,
                        onContinueInNewPane: continuation ? continueInNewPane : undefined,
                        continuationHeld,
                        harnessChoices: chatHarnesses,
                        executionMode: session.executionMode,
                        onExecutionModeChange: onSetSessionExecutionMode
                          ? (mode) => onSetSessionExecutionMode(session.id, mode)
                          : undefined,
                      })}
                    </div>
                  ) : null}
                </>
              );
            }
            case "browser": {
              const designFeedbackTargetsForTab = Object.values(sessions).map((candidateSession) => ({
                sessionId: candidateSession.id,
                workspaceId: candidateSession.workspaceId,
                label:
                  "sessionId" in tab && tab.sessionId === candidateSession.id ? tab.label : candidateSession.id,
              }));
              const browserState = content.browser ?? {
                browserId: content.browserId ?? "",
                url: content.url ?? "about:blank",
                title: content.title ?? null,
                loading: content.loading ?? false,
                canGoBack: content.canGoBack ?? false,
                canGoForward: content.canGoForward ?? false,
                profileId: content.profileId,
                zoomFactor: content.zoomFactor,
                loadError: content.loadError ?? null,
                worktreePath: content.worktreePath,
                worktreeLabel: content.worktreeLabel,
              };
              const browserTab: BrowserTab = {
                id: tab.id,
                kind: "browser",
                label: (tab.kind === "browser" ? tab.label : browserState.title) || tab.label,
                browserId: browserState.browserId ?? "",
                url: browserState.url ?? "",
                title: browserState.title ?? null,
                loading: browserState.loading ?? false,
                canGoBack: browserState.canGoBack ?? false,
                canGoForward: browserState.canGoForward ?? false,
                profileId: browserState.profileId,
                zoomFactor: browserState.zoomFactor,
                loadError: browserState.loadError ?? null,
                worktreePath: browserState.worktreePath,
                worktreeLabel: browserState.worktreeLabel,
                pinned: tab.pinned,
              };
              const browserPaneDragHandle: BrowserPaneDragHandleProps = {
                setNodeRef: (node) => {
                  draggable.setNodeRef(node);
                  draggable.setActivatorNodeRef?.(node);
                },
                attributes: draggable.attributes,
                listeners: draggable.listeners,
                isDragging: draggable.isDragging,
                onPointerDown: (event) => {
                  if (event.button !== 0) return;
                  if (isInteractiveTarget(event.target as HTMLElement | null)) return;
                  handleFocusedByPointerRef.current = true;
                  focusPaneInput();
                  draggable.listeners?.onPointerDown?.(event);
                },
                onKeyDown: (event) => {
                  if (event.target !== event.currentTarget || isInteractiveTarget(event.target as HTMLElement | null)) {
                    return;
                  }
                  const isActivationKey =
                    event.key === "Enter" || event.key === " " || event.code === "Enter" || event.code === "Space";
                  if (handleFocusedByPointerRef.current && isActivationKey) return;
                  draggable.listeners?.onKeyDown?.(event);
                },
                onClick: (event) => {
                  if (isInteractiveTarget(event.target as HTMLElement | null)) return;
                  focusPaneInput();
                },
                onContextMenu: (event) => openPaneContextMenu(event, false),
                onFocusCapture: () => setIsFocusedWithin(true),
                onBlurCapture: (event) => {
                  if (event.target === event.currentTarget) handleFocusedByPointerRef.current = false;
                  const nextTarget = event.relatedTarget;
                  if (!(nextTarget instanceof Element) || !event.currentTarget.contains(nextTarget)) {
                    setIsFocusedWithin(false);
                  }
                },
                trailingActions: (
                  <>
                    {onTogglePaneExpanded && !isOnlyLeaf ? (
                      <IconButton
                        label={isExpanded ? "Restore split view" : "Maximize pane"}
                        data-testid="pane-toggle-expanded"
                        data-pane-expanded={isExpanded ? "true" : undefined}
                        size="sm"
                        className="size-6 rounded p-0 text-muted-foreground hover:bg-accent/60 hover:text-foreground"
                        onPointerDown={(event) => event.stopPropagation()}
                        onClick={(event) => {
                          event.stopPropagation();
                          onTogglePaneExpanded(tab.id, leafId);
                        }}
                      >
                        {isExpanded ? <Minimize2 className="size-3.5" /> : <Maximize2 className="size-3.5" />}
                      </IconButton>
                    ) : null}
                    {!isOnlyLeaf ? (
                      <IconButton
                        label="Detach browser pane"
                        data-testid="pane-browser-detach"
                        data-shortcut="tab.close"
                        size="sm"
                        className="size-6 rounded p-0 text-muted-foreground hover:bg-accent/60 hover:text-foreground"
                        onPointerDown={(event) => event.stopPropagation()}
                        onClick={(event) => {
                          event.stopPropagation();
                          closePaneOrDetachBrowser();
                        }}
                        onContextMenu={(event) => {
                          openPaneContextMenu(event, true);
                        }}
                      >
                        <X className="size-3.5" />
                      </IconButton>
                    ) : null}
                  </>
                ),
                moreActions: (
                  <>
                    <IconButton
                      label="Split pane right"
                      size="sm"
                      className="size-6 rounded p-0 text-muted-foreground hover:bg-accent/60 hover:text-foreground"
                      onPointerDown={(event) => event.stopPropagation()}
                      onClick={(event) => {
                        event.stopPropagation();
                        onSplitPane(tab.id, leafId, "horizontal");
                      }}
                    >
                      <Columns2 className="size-3.5" />
                    </IconButton>
                    <IconButton
                      label="Split pane down"
                      size="sm"
                      className="size-6 rounded p-0 text-muted-foreground hover:bg-accent/60 hover:text-foreground"
                      onPointerDown={(event) => event.stopPropagation()}
                      onClick={(event) => {
                        event.stopPropagation();
                        onSplitPane(tab.id, leafId, "vertical");
                      }}
                    >
                      <Rows2 className="size-3.5" />
                    </IconButton>
                    {advancedFeatures && onSplitWithBrowser ? (
                      <IconButton
                        label="Split pane right with browser"
                        data-testid="pane-split-browser"
                        size="sm"
                        className="size-6 rounded p-0 text-muted-foreground hover:bg-accent/60 hover:text-foreground"
                        onPointerDown={(event) => event.stopPropagation()}
                        onClick={(event) => {
                          event.stopPropagation();
                          onSplitWithBrowser(tab.id, leafId, "horizontal");
                        }}
                      >
                        <Globe className="size-3.5" />
                      </IconButton>
                    ) : null}
                    {onSplitWithRemoteDesktop ? (
                      <IconButton
                        label="Split pane right with remote desktop"
                        data-testid="pane-split-remote-desktop"
                        size="sm"
                        className="size-6 rounded p-0 text-muted-foreground hover:bg-accent/60 hover:text-foreground"
                        onPointerDown={(event) => event.stopPropagation()}
                        onClick={(event) => {
                          event.stopPropagation();
                          onSplitWithRemoteDesktop(tab.id, leafId, "horizontal");
                        }}
                      >
                        <Monitor className="size-3.5" />
                      </IconButton>
                    ) : null}
                    {onSplitWithMail ? (
                      <IconButton
                        label="Split pane right with mail"
                        data-testid="pane-split-mail"
                        size="sm"
                        className="size-6 rounded p-0 text-muted-foreground hover:bg-accent/60 hover:text-foreground"
                        onPointerDown={(event) => event.stopPropagation()}
                        onClick={(event) => {
                          event.stopPropagation();
                          onSplitWithMail(tab.id, leafId, "horizontal");
                        }}
                      >
                        <Mail className="size-3.5" />
                      </IconButton>
                    ) : null}
                  </>
                ),
              };
              return (
                <BrowserPane
                  tab={browserTab}
                  workspaceId={workspaceId}
                  visible={browserPanesVisible}
                  onNavigate={(url) => onNavigateBrowserTab(tab.id, url, browserTab.browserId)}
                  onReload={(options) => onReloadBrowserTab(tab.id, browserTab.browserId, options)}
                  designFeedbackTargets={designFeedbackTargetsForTab}
                  paneDragHandle={browserPaneDragHandle}
                  onAskAgent={onAskBrowserAgent ? () => onAskBrowserAgent(tab.id, browserTab) : undefined}
                />
              );
            }
            case "file": {
              const filePaneDragHandle: BrowserPaneDragHandleProps = {
                setNodeRef: (node) => {
                  draggable.setNodeRef(node);
                  draggable.setActivatorNodeRef?.(node);
                },
                attributes: draggable.attributes,
                listeners: draggable.listeners,
                isDragging: draggable.isDragging,
                onPointerDown: (event) => {
                  if (event.button !== 0) return;
                  if (isInteractiveTarget(event.target as HTMLElement | null)) return;
                  handleFocusedByPointerRef.current = true;
                  focusPaneInput();
                  draggable.listeners?.onPointerDown?.(event);
                },
                onKeyDown: (event) => {
                  if (event.target !== event.currentTarget || isInteractiveTarget(event.target as HTMLElement | null)) {
                    return;
                  }
                  const isActivationKey =
                    event.key === "Enter" || event.key === " " || event.code === "Enter" || event.code === "Space";
                  if (handleFocusedByPointerRef.current && isActivationKey) return;
                  draggable.listeners?.onKeyDown?.(event);
                },
                onClick: (event) => {
                  if (isInteractiveTarget(event.target as HTMLElement | null)) return;
                  focusPaneInput();
                },
                onContextMenu: (event) => openPaneContextMenu(event, false),
                onFocusCapture: () => setIsFocusedWithin(true),
                onBlurCapture: (event) => {
                  if (event.target === event.currentTarget) handleFocusedByPointerRef.current = false;
                  const nextTarget = event.relatedTarget;
                  if (!(nextTarget instanceof Element) || !event.currentTarget.contains(nextTarget)) {
                    setIsFocusedWithin(false);
                  }
                },
                trailingActions: (
                  <>
                    {onTogglePaneExpanded && !isOnlyLeaf ? (
                      <IconButton
                        label={isExpanded ? "Restore split view" : "Maximize pane"}
                        data-testid="pane-toggle-expanded"
                        data-pane-expanded={isExpanded ? "true" : undefined}
                        size="sm"
                        className="size-6 rounded p-0 text-muted-foreground hover:bg-accent/60 hover:text-foreground"
                        onPointerDown={(event) => event.stopPropagation()}
                        onClick={(event) => {
                          event.stopPropagation();
                          onTogglePaneExpanded(tab.id, leafId);
                        }}
                      >
                        {isExpanded ? <Minimize2 className="size-3.5" /> : <Maximize2 className="size-3.5" />}
                      </IconButton>
                    ) : null}
                    {!isOnlyLeaf ? (
                      <IconButton
                        label="Close pane"
                        data-shortcut="tab.close"
                        size="sm"
                        className="size-6 rounded p-0 text-muted-foreground hover:bg-accent/60 hover:text-foreground"
                        onPointerDown={(event) => event.stopPropagation()}
                        onClick={(event) => {
                          event.stopPropagation();
                          onClosePane(tab.id, leafId);
                        }}
                        onContextMenu={(event) => {
                          openPaneContextMenu(event, true);
                        }}
                      >
                        <X className="size-3.5" />
                      </IconButton>
                    ) : null}
                  </>
                ),
                moreActions: (
                  <>
                    <IconButton
                      label="Split pane right"
                      size="sm"
                      className="size-6 rounded p-0 text-muted-foreground hover:bg-accent/60 hover:text-foreground"
                      onPointerDown={(event) => event.stopPropagation()}
                      onClick={(event) => {
                        event.stopPropagation();
                        onSplitPane(tab.id, leafId, "horizontal");
                      }}
                    >
                      <Columns2 className="size-3.5" />
                    </IconButton>
                    <IconButton
                      label="Split pane down"
                      size="sm"
                      className="size-6 rounded p-0 text-muted-foreground hover:bg-accent/60 hover:text-foreground"
                      onPointerDown={(event) => event.stopPropagation()}
                      onClick={(event) => {
                        event.stopPropagation();
                        onSplitPane(tab.id, leafId, "vertical");
                      }}
                    >
                      <Rows2 className="size-3.5" />
                    </IconButton>
                    {advancedFeatures && onSplitWithBrowser ? (
                      <IconButton
                        label="Split pane right with browser"
                        data-testid="pane-split-browser"
                        size="sm"
                        className="size-6 rounded p-0 text-muted-foreground hover:bg-accent/60 hover:text-foreground"
                        onPointerDown={(event) => event.stopPropagation()}
                        onClick={(event) => {
                          event.stopPropagation();
                          onSplitWithBrowser(tab.id, leafId, "horizontal");
                        }}
                      >
                        <Globe className="size-3.5" />
                      </IconButton>
                    ) : null}
                    {onSplitWithRemoteDesktop ? (
                      <IconButton
                        label="Split pane right with remote desktop"
                        data-testid="pane-split-remote-desktop"
                        size="sm"
                        className="size-6 rounded p-0 text-muted-foreground hover:bg-accent/60 hover:text-foreground"
                        onPointerDown={(event) => event.stopPropagation()}
                        onClick={(event) => {
                          event.stopPropagation();
                          onSplitWithRemoteDesktop(tab.id, leafId, "horizontal");
                        }}
                      >
                        <Monitor className="size-3.5" />
                      </IconButton>
                    ) : null}
                    {onSplitWithMail ? (
                      <IconButton
                        label="Split pane right with mail"
                        data-testid="pane-split-mail"
                        size="sm"
                        className="size-6 rounded p-0 text-muted-foreground hover:bg-accent/60 hover:text-foreground"
                        onPointerDown={(event) => event.stopPropagation()}
                        onClick={(event) => {
                          event.stopPropagation();
                          onSplitWithMail(tab.id, leafId, "horizontal");
                        }}
                      >
                        <Mail className="size-3.5" />
                      </IconButton>
                    ) : null}
                  </>
                ),
              };
              return (
                <FilePreviewPane
                  previewId={content.previewId}
                  remote={content.remote}
                  path={content.path}
                  backendSessionId={content.backendSessionId}
                  line={content.line}
                  col={content.col}
                  workspaceId={content.workspaceId}
                  visible={tabVisible}
                  paneDragHandle={filePaneDragHandle}
                />
              );
            }
            case "remoteDesktop":
              return (
                <RemoteDesktopPane
                  hostId={content.hostId}
                  label={tab.label}
                  visible={tabVisible && !hiddenByZoom}
                  occluded={showsDropFeedback}
                />
              );
            case "remoteBrowser":
              return (
                <React.Suspense fallback={null}>
                  <RemoteBrowserPane
                    hostId={content.hostId}
                    browserId={content.browserId}
                    visible={tabVisible && !hiddenByZoom}
                  />
                </React.Suspense>
              );
            case "dag": {
              return <DagGraphView runId={content.runId ?? undefined} />;
            }
            case "mail":
              return <MailPane visible={tabVisible && !hiddenByZoom} />;
          }
        })()}
      </div>
    </div>
    </NativeTerminalVisibilityProvider>
  );
}, arePaneLeafPropsEqual);

type PaneResizeDividerProps = {
  direction: PaneDirection;
  ratio: number;
  onDragStart?: () => ResolvedSeam | null;
  onEqualize?: () => void;
  onRatioChange: (ratio: number, options?: { isolated?: boolean; seam?: ResolvedSeam | null }) => void;
  /** Tells the layout owner that a resize owns the window, so native surfaces can yield. */
  onResizeStart?: (direction: PaneDirection) => void;
  onResizeEnd?: () => void;
  ariaLabel?: string;
};

function PaneResizeDivider({
  direction,
  ratio,
  onDragStart,
  onEqualize,
  onRatioChange,
  onResizeStart,
  onResizeEnd,
  ariaLabel = "Resize terminal panes",
}: PaneResizeDividerProps) {
  const dividerRef = useRef<HTMLDivElement>(null);
  const cleanupRef = useRef<(() => void) | null>(null);
  const lastClickRef = useRef<{ time: number; x: number; y: number } | null>(null);
  const isHorizontal = direction === "horizontal";

  useEffect(() => {
    return () => {
      if (cleanupRef.current) {
        cleanupRef.current();
        cleanupRef.current = null;
      }
    };
  }, []);

  // An interrupted drag (window blur, capture transfer, element removal) must still end the
  // resize: the mask and the resize cursor live in the layout owner and would never be cleared
  // by a pointerup that goes to a native surface instead of this window.
  const handleLostPointerCapture = () => {
    if (!cleanupRef.current) return;
    cleanupRef.current();
    cleanupRef.current = null;
  };

  const handlePointerDown = (event: React.PointerEvent) => {
    event.preventDefault();
    const parent = dividerRef.current?.parentElement;
    if (!parent) return;

    if (cleanupRef.current) {
      cleanupRef.current();
      cleanupRef.current = null;
    }

    // Capturing keeps pointermove/pointerup routed here even when the cursor crosses a native
    // surface, which would otherwise swallow the release and leave the resize running forever.
    const pointerId = event.pointerId;
    try {
      event.currentTarget.setPointerCapture?.(pointerId);
    } catch {
      // The pointer may already be released; the window listeners still end the drag.
    }
    onResizeStart?.(direction);
    document.body.style.cursor = isHorizontal ? "col-resize" : "row-resize";

    const seam = onDragStart?.() ?? null;
    const originX = event.clientX;
    const originY = event.clientY;
    // Only a primary left-button press can form a click pair; a secondary mouse button or an
    // additional touch contact must never trigger the equalize.
    const clickEligible = event.button === 0 && event.isPrimary !== false;
    const movedRef = { current: false };
    const isolatedRef = { current: Boolean(event.altKey) };
    const seamRef = { current: seam };
    const pendingRatioRef = { current: null as number | null };
    let frameId: number | null = null;
    // pointerup, lostpointercapture and unmount can all arrive for one press; the resize must
    // be torn down exactly once so the owner is told a single time that it ended.
    let finished = false;

    const flushRatio = (r: number) => {
      onRatioChange(r, { isolated: isolatedRef.current, seam: seamRef.current });
    };

    const scheduleRatio = (r: number) => {
      pendingRatioRef.current = r;
      if (typeof requestAnimationFrame !== "function") {
        flushRatio(r);
        return;
      }
      if (frameId === null) {
        frameId = requestAnimationFrame(() => {
          frameId = null;
          if (pendingRatioRef.current !== null) {
            flushRatio(pendingRatioRef.current);
            pendingRatioRef.current = null;
          }
        });
      }
    };

    const handlePointerMove = (pointerEvent: PointerEvent) => {
      if (
        Math.abs(pointerEvent.clientX - originX) > DIVIDER_DOUBLE_CLICK_SLOP_PX ||
        Math.abs(pointerEvent.clientY - originY) > DIVIDER_DOUBLE_CLICK_SLOP_PX
      ) {
        // A real resize: this press is not a click, and it breaks any pending click pair.
        movedRef.current = true;
        lastClickRef.current = null;
      }
      isolatedRef.current = pointerEvent.altKey;
      const parentNow = dividerRef.current?.parentElement;
      if (!parentNow) return;
      const rect = parentNow.getBoundingClientRect();
      const totalSize = isHorizontal ? rect.width : rect.height;
      if (totalSize <= 0) return;
      if (totalSize <= MIN_PANE_SIZE_PX * 2) {
        scheduleRatio(0.5);
        return;
      }
      const position = isHorizontal ? pointerEvent.clientX - rect.left : pointerEvent.clientY - rect.top;
      const minimumRatio = MIN_PANE_SIZE_PX / totalSize;
      const clampedRatio = Math.max(minimumRatio, Math.min(1 - minimumRatio, position / totalSize));
      scheduleRatio(Number(clampedRatio.toFixed(4)));
    };

    const cleanup = () => {
      if (finished) return;
      finished = true;
      // Clear the ref first: releasing capture fires lostpointercapture synchronously, and that
      // handler must find nothing left to tear down.
      cleanupRef.current = null;
      try {
        const element = dividerRef.current;
        if (element?.hasPointerCapture?.(pointerId)) element.releasePointerCapture(pointerId);
      } catch {
        // Capture may already be gone; the listeners below are the real teardown.
      }
      document.body.style.cursor = "";
      window.removeEventListener("pointermove", handlePointerMove);
      window.removeEventListener("pointerup", handlePointerUp);
      window.removeEventListener("pointercancel", cleanup);
      if (frameId !== null) {
        cancelAnimationFrame(frameId);
        frameId = null;
      }
      if (pendingRatioRef.current !== null) {
        flushRatio(pendingRatioRef.current);
        pendingRatioRef.current = null;
      }
      onResizeEnd?.();
    };

    const handlePointerUp = () => {
      // Decide on the click pair before cleanup, which flushes any pending jitter ratio; the
      // equalize must be the last ratio written for this press.
      let equalize = false;
      if (clickEligible && !movedRef.current) {
        const now = Date.now();
        const previousClick = lastClickRef.current;
        lastClickRef.current = { time: now, x: originX, y: originY };
        if (
          previousClick &&
          now - previousClick.time <= DIVIDER_DOUBLE_CLICK_MS &&
          Math.abs(originX - previousClick.x) <= DIVIDER_DOUBLE_CLICK_SLOP_PX &&
          Math.abs(originY - previousClick.y) <= DIVIDER_DOUBLE_CLICK_SLOP_PX
        ) {
          lastClickRef.current = null;
          equalize = true;
        }
      }

      cleanup();

      if (equalize) {
        if (onEqualize) onEqualize();
        else onRatioChange(0.5, { isolated: false, seam: seamRef.current });
      }
    };

    cleanupRef.current = cleanup;
    window.addEventListener("pointermove", handlePointerMove);
    window.addEventListener("pointerup", handlePointerUp);
    window.addEventListener("pointercancel", cleanup);
  };

  return (
    <div
      ref={dividerRef}
      role="separator"
      aria-label={ariaLabel}
      aria-orientation={isHorizontal ? "vertical" : "horizontal"}
      aria-valuenow={Math.round(ratio * 100)}
      data-divider-hit-target="true"
      onPointerDown={handlePointerDown}
      onLostPointerCapture={handleLostPointerCapture}
      className={`no-drag relative z-20 shrink-0 touch-none ${
        isHorizontal ? "w-px cursor-col-resize" : "h-px cursor-row-resize"}`}
      style={{ backgroundColor: "var(--terminal-divider)" }}
    >
      <span
        data-divider-hit-area="true"
        className={`absolute z-10 ${
          isHorizontal ? "-inset-x-1 inset-y-0 cursor-col-resize" : "-inset-y-1 inset-x-0 cursor-row-resize"}`}
      />
    </div>
  );
}
