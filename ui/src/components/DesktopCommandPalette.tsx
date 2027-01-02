import {
  Activity,
  AppWindow,
  Bell,
  Bot,
  CheckCheck,
  Columns2,
  Copy,
  FolderGit2,
  FolderOpen,
  GitBranch,
  Globe,
  HardDrive,
  History,
  Keyboard,
  Layers,
  Mail,
  MessageSquare,
  Monitor,
  Palette,
  Pin,
  PinOff,
  Play,
  Plus,
  RefreshCw,
  RotateCcw,
  Settings,
  Sparkles,
  SquarePen,
  TerminalSquare,
  Trash2,
  X,
} from "lucide-react";
import { useCallback, useMemo, useSyncExternalStore } from "react";
import { toast } from "sonner";

import { toastError } from "../lib/toastError";

import type { ActivitySummary } from "../lib/activity";
import { useAdvancedFeatures } from "../lib/advancedFeatures";
import { cycleAppearanceTheme, openAppearanceSurface } from "../lib/appearanceCommands";
import { clearThemeDraftPreview, type useAppearanceSettings } from "../lib/appearanceSettings";
import {
  attentionKeyString,
  attentionLocationLabel,
  type AttentionItem,
  type AttentionKind,
} from "../lib/attentionTypes";
import { copyTextToClipboard } from "../lib/clipboard";
import { useMailPaletteBridge } from "../lib/commandPalette/mailBridge";
import { recordPaletteMru, usePaletteMru } from "../lib/commandPalette/mru";
import type { PaletteBadge, PaletteItem, PaletteSubAction } from "../lib/commandPalette/types";
import { resolveHostDisplayLabel } from "../lib/machineLabel";
import type { RemoteContext } from "../lib/machineNavigation";
import { chatSupportedAgents, loadLastChatAgentId, orderChatAgents } from "../lib/paneChatPreferences";
import { getSessionStatusSnapshot, subscribeSessionStatusStore } from "../lib/sessionStatusStore";
import {
  buildPaletteCommandsFromRegistry,
  isMacShortcutPlatform,
  resolvedShortcuts,
  shortcutLabel,
  type ShortcutCommandContext,
  type ShortcutHandlers,
} from "../lib/shortcuts";
import { useShortcutOverrides, useShortcutPreset } from "../lib/shortcutOverrides";
import type { ActivityMode } from "../lib/sidebarPersistence";
import { getCachedSshHosts, subscribeSshHosts, type SshHost } from "../lib/sshHosts";
import { staticTabLabel } from "../lib/tabTitle";
import { revealPath, type RegisteredProject, type WorkspaceAction } from "../lib/tauri";
import { actionCategoryLabel, formatWorkspaceActionCommand } from "../lib/workspaceActions";
import { isTerminalTab, type Worktree } from "../lib/types";
import {
  browserStore,
  DEFAULT_SPACE_NAME,
  selectActiveBrowserId,
  selectFocusedBrowserId,
  useBrowserStore,
} from "../state/browserStore";
import { collectLeafIds, findLeaf, type PaneView } from "../state/paneTree";
import { remoteDesktopStore } from "../state/remoteDesktopStore";
import { remoteHostStore, selectHostList } from "../state/remoteHostStore";
import {
  useWorkspaceActivity,
  type WorkspaceActivitySource,
  type WorkspaceActivityViews,
  type WorkspaceState,
} from "../state/workspaceStore";
import { CommandPalette } from "./CommandPalette";
import { SETTINGS_NAV_SECTIONS } from "./settings/sections";
import type { SectionId } from "./settings/types";
import { worktreeActivityKey } from "./sidebar/sidebarModel";
import { fileManagerActionLabel } from "./WorktreeList";

const EMPTY_SSH_HOSTS: readonly SshHost[] = [];
const getSshHostsSnapshot = (): readonly SshHost[] => getCachedSshHosts() ?? EMPTY_SSH_HOSTS;

export type PaletteAgent = {
  readonly name: string;
  readonly command: string;
  readonly args: string;
  readonly enabled?: boolean;
  readonly available?: boolean;
};

export type DesktopCommandPaletteProps = {
  open: boolean;
  activityMode: ActivityMode;
  projects: readonly RegisteredProject[];
  activeProject: RegisteredProject;
  state: WorkspaceState;
  inactiveProjectWorktrees: Readonly<Record<string, readonly Worktree[]>>;
  activity: WorkspaceActivitySource;
  inboxItems: readonly AttentionItem[];
  agents?: readonly PaletteAgent[];
  defaultAgentId?: string | null;
  chatLaunchAvailable?: boolean;
  appearance?: Pick<ReturnType<typeof useAppearanceSettings>, "settings" | "updateSettings"> & { onOpen: () => void };
  shortcutHandlers?: ShortcutHandlers;
  shortcutContext?: ShortcutCommandContext;
  onSelectProject: (project: RegisteredProject) => void;
  onSelectWorktree: (worktree: Worktree) => void;
  onSelectTab: (tabId: string) => void;
  onSelectActivityMode: (mode: ActivityMode) => void;
  onFocusInboxItem: (item: AttentionItem) => void;
  onAcknowledgeInboxItem?: (item: AttentionItem) => void;
  onAcknowledgeAllInbox?: () => void;
  onCreateWorktree?: (project?: RegisteredProject) => void;
  onDeleteWorktree?: (worktree: Worktree) => void;
  onResetWorktreeAgentState?: (worktree: Worktree) => void;
  onManageDisk?: (project: RegisteredProject) => void;
  onOpenHistory?: (project: RegisteredProject) => void;
  onRemoveProject?: (project: RegisteredProject) => void;
  workspaceActions?: readonly WorkspaceAction[];
  onRunWorkspaceAction?: (action: WorkspaceAction) => void;
  onAddTerminalTab?: (shell?: string, worktree?: Worktree) => void;
  onLaunchAgent?: (agent: PaletteAgent) => void;
  onNewChat?: (agent: PaletteAgent) => void;
  onToggleTabPin?: (tabId: string, pinned: boolean) => void;
  onRenameTab?: (tabId: string, label: string) => void;
  onCloseTab?: (tabId: string) => void;
  onCloseOtherTabs?: (tabId: string) => void;
  onCloseTabsToRight?: (tabId: string) => void;
  onResetTabAgentState?: (tabId: string) => void;
  onRestartPane?: (tabId?: string) => void;
  onDetachPaneToTab?: (tabId: string, leafId: string) => void;
  onSetPaneView?: (tabId: string, leafId: string, view: PaneView) => void;
  canActivePaneChat?: boolean;
  activePaneView?: PaneView | null;
  onOpenTabInSplit?: (tabId: string) => void;
  canOpenTabInSplit?: (tabId: string) => boolean;
  onOpenBrowserFullscreen?: (browserId: string) => void;
  onOpenBrowserBeside?: (browserId: string) => void;
  onCloseBrowserSession?: (browserId: string) => void;
  /** Machine Remote Desktop mode shows, if any. */
  remoteDesktopHostId?: string | null;
  onOpenRemoteDesktop?: (hostId: string, label: string) => void;
  onOpenRemoteDesktopBeside?: (hostId: string) => void;
  onOpenMail?: () => void;
  onSplitWithBrowser?: () => void;
  onSplitWithRemoteDesktop?: () => void;
  onSplitWithMail?: () => void;
  onNewWindow?: () => void;
  onOpenSettings: (section?: SectionId, remoteContext?: RemoteContext) => void;
  onOpenResources?: () => void;
  onOpenOnboarding?: () => void;
  onClose: () => void;
};

const SELF_COMMAND_IDS = new Set(["commandPalette.open"]);

const selectPaletteActivity = (views: WorkspaceActivityViews) => ({
  activityByWorktreePath: views.worktreeActivity,
  activityByWorktreeKey: views.worktreeActivityByKey,
});

function sameActivityViews(
  a: ReturnType<typeof selectPaletteActivity>,
  b: ReturnType<typeof selectPaletteActivity>,
): boolean {
  return a.activityByWorktreePath === b.activityByWorktreePath && a.activityByWorktreeKey === b.activityByWorktreeKey;
}

function worktreeFolderName(path: string): string {
  return path.split(/[\\/]/).filter(Boolean).pop() ?? path;
}

function projectDisplayName(project: RegisteredProject): string {
  const folder = project.repoRoot.split(/[\\/]/).filter(Boolean).pop();
  return folder && folder !== "." ? folder : project.workspaceId;
}

function projectHostLabel(project: RegisteredProject): string | null {
  if (!project.target || project.target.kind === "local") return null;
  if (project.hostLabel) return project.hostLabel;
  if (project.target.kind === "ssh") return project.target.hostId ?? "SSH";
  if (project.target.kind === "pairedDaemon") return project.target.hostId ?? "Paired";
  return null;
}

function branchLabel(worktree: Worktree): string {
  return worktree.branch ? worktree.branch.replace(/^refs\/heads\//, "") : "detached";
}

function compactUrl(rawUrl: string): string {
  try {
    const url = new URL(rawUrl);
    const path = url.pathname === "/" ? "" : url.pathname;
    return `${url.host}${path}`;
  } catch {
    return rawUrl;
  }
}

function attentionRankFor(kind: AttentionKind): number {
  switch (kind) {
    case "approval":
      return 50;
    case "question":
      return 40;
    case "failed":
      return 30;
    case "completed":
      return 20;
    case "bell":
      return 10;
    case "mail":
      return 8;
    case "system":
      return 5;
  }
}

function attentionBadgeFor(kind: AttentionKind): PaletteBadge {
  switch (kind) {
    case "approval":
      return { label: "Approval", tone: "warning", dot: "waiting" };
    case "question":
      return { label: "Needs input", tone: "warning", dot: "waiting" };
    case "failed":
      return { label: "Failed", tone: "destructive", dot: "waiting" };
    case "completed":
      return { label: "Done", tone: "success", dot: "done" };
    case "bell":
      return { label: "Bell", tone: "muted", dot: "unread" };
    case "mail":
      return { label: "Mail", tone: "muted", dot: "unread" };
    case "system":
      return { label: "Notice", tone: "muted", dot: "unread" };
  }
}

function worktreeBadgeFromActivity(summary: ActivitySummary | undefined, hostLabel: string | null): PaletteBadge | undefined {
  if (summary?.hasWaiting) return { label: "Needs input", tone: "warning", dot: "waiting" };
  if (summary?.hasWorking) return { label: "Running", tone: "working", dot: "working" };
  if (summary?.hasDone) return { label: "Done", tone: "success", dot: "done" };
  if (hostLabel) return { label: hostLabel, tone: "muted" };
  return undefined;
}

function copyPathWithToast(path: string, label = "Path"): void {
  void copyTextToClipboard(path).then((ok) => {
    if (ok) toast.success(`${label} copied to clipboard`);
    else toast.error(`Failed to copy ${label.toLowerCase()}`);
  });
}

function revealPathWithToast(path: string): void {
  void revealPath(path).catch((err: unknown) => {
    toastError(err, "Couldn't open that folder.");
  });
}

function isRemoteProject(project: RegisteredProject): boolean {
  return Boolean(project.target && project.target.kind !== "local");
}

function canCreateWorktreeFor(project: RegisteredProject): boolean {
  return project.gitRoot !== null && project.target?.kind !== "ssh";
}

export function DesktopCommandPalette({
  open,
  activityMode,
  projects,
  activeProject,
  state,
  inactiveProjectWorktrees,
  activity,
  inboxItems,
  agents = [],
  defaultAgentId = null,
  chatLaunchAvailable = false,
  appearance,
  shortcutHandlers,
  shortcutContext,
  onSelectProject,
  onSelectWorktree,
  onSelectTab,
  onSelectActivityMode,
  onFocusInboxItem,
  onAcknowledgeInboxItem,
  onAcknowledgeAllInbox,
  onCreateWorktree,
  onDeleteWorktree,
  onResetWorktreeAgentState,
  onManageDisk,
  onOpenHistory,
  onRemoveProject,
  workspaceActions = [],
  onRunWorkspaceAction,
  onAddTerminalTab,
  onLaunchAgent,
  onNewChat,
  onToggleTabPin,
  onRenameTab,
  onCloseTab,
  onCloseOtherTabs,
  onCloseTabsToRight,
  onResetTabAgentState,
  onRestartPane,
  onDetachPaneToTab,
  onSetPaneView,
  canActivePaneChat = false,
  activePaneView = null,
  onOpenTabInSplit,
  canOpenTabInSplit,
  onOpenBrowserFullscreen,
  onOpenBrowserBeside,
  onCloseBrowserSession,
  remoteDesktopHostId = null,
  onOpenRemoteDesktop,
  onOpenRemoteDesktopBeside,
  onOpenMail,
  onSplitWithBrowser,
  onSplitWithRemoteDesktop,
  onSplitWithMail,
  onNewWindow,
  onOpenSettings,
  onOpenResources,
  onOpenOnboarding,
  onClose,
}: DesktopCommandPaletteProps) {
  const mruKeys = usePaletteMru();
  const mailBridge = useMailPaletteBridge();
  const { activityByWorktreePath, activityByWorktreeKey } = useWorkspaceActivity(
    activity,
    selectPaletteActivity,
    sameActivityViews,
  );
  const browserTabs = useBrowserStore((s) => s.tabs, browserStore);
  const browserSpaces = useBrowserStore((s) => s.spaces, browserStore);
  const browserMru = useBrowserStore((s) => s.mru, browserStore);
  const browserSplitAttachments = useBrowserStore((s) => s.splitAttachments, browserStore);
  const browserActiveSpaceId = useBrowserStore((s) => s.activeSpaceId, browserStore);
  const browserActiveId = useBrowserStore((s) => selectActiveBrowserId(s), browserStore);
  const browserFocusedId = useBrowserStore((s) => selectFocusedBrowserId(s), browserStore);
  const remoteHostState = useSyncExternalStore(
    remoteHostStore.subscribe,
    remoteHostStore.getState,
    remoteHostStore.getState,
  );
  const sshHosts = useSyncExternalStore(
    subscribeSshHosts,
    getSshHostsSnapshot,
    getSshHostsSnapshot,
  );
  const sessionStatus = useSyncExternalStore(
    subscribeSessionStatusStore,
    getSessionStatusSnapshot,
    getSessionStatusSnapshot,
  );
  const rdSessions = useSyncExternalStore(
    remoteDesktopStore.subscribe,
    () => remoteDesktopStore.getState().sessions,
    () => remoteDesktopStore.getState().sessions,
  );

  const isMac = isMacShortcutPlatform();
  const advancedFeatures = useAdvancedFeatures();
  const { overrides: shortcutOverrides } = useShortcutOverrides();
  const { preset: shortcutPreset } = useShortcutPreset(isMac);
  const resolved = useMemo(
    () => resolvedShortcuts(shortcutOverrides, shortcutPreset, isMac),
    [isMac, shortcutOverrides, shortcutPreset],
  );

  const activeBrowserTab = browserActiveId ? browserTabs[browserActiveId] ?? null : null;

  const handleRecordMru = useCallback((key: string) => {
    recordPaletteMru(key);
  }, []);

  const revealWorktreesAndSelect = useCallback(
    (worktree: Worktree) => {
      if (activityMode !== "worktrees") onSelectActivityMode("worktrees");
      onSelectWorktree(worktree);
    },
    [activityMode, onSelectActivityMode, onSelectWorktree],
  );

  const revealWorktreesAndSelectProject = useCallback(
    (project: RegisteredProject) => {
      if (activityMode !== "worktrees") onSelectActivityMode("worktrees");
      onSelectProject(project);
    },
    [activityMode, onSelectActivityMode, onSelectProject],
  );

  const revealWorktreesAndSelectTab = useCallback(
    (tabId: string) => {
      if (activityMode !== "worktrees") onSelectActivityMode("worktrees");
      onSelectTab(tabId);
    },
    [activityMode, onSelectActivityMode, onSelectTab],
  );

  const activeTab = useMemo(
    () => state.layout.tabs.find((tab) => tab.id === state.layout.activeTabId) ?? state.layout.tabs[0] ?? null,
    [state.layout.activeTabId, state.layout.tabs],
  );
  const activeLayout = activeTab ? state.layout.layoutsByTabId?.[activeTab.id] : undefined;
  const activeLeafCount = activeLayout?.root ? collectLeafIds(activeLayout.root).length : 0;
  const activeLeafId = activeLayout?.activeLeafId ?? (activeLayout?.root ? collectLeafIds(activeLayout.root)[0] : null);
  const resolvedActivePaneView = useMemo<PaneView | null>(() => {
    if (activePaneView !== null) return activePaneView;
    if (!activeLayout?.root || !activeLeafId) return null;
    const leaf = findLeaf(activeLayout.root, activeLeafId);
    const content = activeLayout.contentsByLeafId?.[activeLeafId];
    if (content && content.kind !== "terminal") return null;
    if (leaf?.kind && leaf.kind !== "terminal") return null;
    return leaf?.view ?? "terminal";
  }, [activeLayout, activeLeafId, activePaneView]);

  const restorableBrowserId = useMemo<string | null>(() => {
    // Only pass a browser id that is actually visible in the active mode, so dismissing the
    // palette from Worktrees/Mail/Remote Desktop never calls focusBrowser on a hidden Maho tab.
    if (activityMode === "browser") return browserFocusedId ?? browserActiveId ?? null;
    if (activityMode === "worktrees" && activeLayout && activeLeafId) {
      const content = activeLayout.contentsByLeafId?.[activeLeafId];
      if (content?.kind === "browser") return content.browserId ?? null;
    }
    return null;
  }, [activeLayout, activeLeafId, activityMode, browserActiveId, browserFocusedId]);

  // MRU keys of everything the current mode already shows; a hidden mode's target stays reachable.
  const activeKeys = useMemo<ReadonlySet<string>>(() => {
    const keys = new Set<string>();
    if (restorableBrowserId) keys.add(`browser:${restorableBrowserId}`);
    if (activityMode === "worktrees") {
      if (state.activeWorktreePath) keys.add(`wt:${activeProject.workspaceId}:${state.activeWorktreePath}`);
      if (activeTab) keys.add(`tab:${activeProject.workspaceId}:${activeTab.id}`);
      const pane = activeLeafId ? activeLayout?.contentsByLeafId?.[activeLeafId] : undefined;
      if (pane?.kind === "remoteDesktop") keys.add(`rd:${pane.hostId}`);
    }
    if (activityMode === "remoteDesktop" && remoteDesktopHostId) keys.add(`rd:${remoteDesktopHostId}`);
    return keys;
  }, [activeLayout, activeLeafId, activeProject.workspaceId, activeTab, activityMode, remoteDesktopHostId, restorableBrowserId, state.activeWorktreePath]);

  const items = useMemo<PaletteItem[]>(() => {
    const list: PaletteItem[] = [];
    const listedCommandIds = new Set<string>();
    const revealLabel = fileManagerActionLabel();
    const splitShortcutLabel = isMac ? "⌥↵" : "Alt+↵";

    // 1. Needs Attention (waiting / approval / failed / completed / bell / mail)
    for (const item of inboxItems) {
      const itemKey = attentionKeyString(item.key);
      const locationLabel = attentionLocationLabel(item);
      const hostLabel =
        item.key.type === "session" && item.key.hostId !== "local"
          ? resolveHostDisplayLabel(item.key.hostId, {
              sessions: sessionStatus.sessions,
              remoteHosts: remoteHostState.hosts,
              sshHosts,
            })
          : null;
      const subActions: PaletteSubAction[] = [
        {
          id: `att:jump:${itemKey}`,
          title: "Jump to session",
          icon: Bell,
          run: () => onFocusInboxItem(item),
        },
      ];
      if (onAcknowledgeInboxItem) {
        subActions.push({
          id: `att:ack:${itemKey}`,
          title: "Acknowledge",
          icon: CheckCheck,
          keepsFocus: true,
          run: () => onAcknowledgeInboxItem(item),
        });
      }
      const subtitleParts = [locationLabel, hostLabel, item.body && item.body !== locationLabel ? item.body : null].filter(Boolean) as string[];
      list.push({
        id: `att:${itemKey}`,
        kind: "attention",
        section: "Needs Attention",
        title: item.title,
        subtitle: subtitleParts.join(" · ") || undefined,
        aliases: [locationLabel, ...(hostLabel ? [hostLabel] : []), ...(item.body ? [item.body] : [])],
        icon: Bell,
        badge: attentionBadgeFor(item.kind),
        attentionRank: attentionRankFor(item.kind),
        run: () => onFocusInboxItem(item),
        subActions,
      });
    }

    // 2. All Worktrees across ALL registered projects
    const seenWorktreeKeys = new Set<string>();
    const pushWorktreeItem = (project: RegisteredProject, worktree: Worktree, isActiveProject: boolean) => {
      const key = `${project.workspaceId}:${worktree.path}`;
      if (seenWorktreeKeys.has(key)) return;
      seenWorktreeKeys.add(key);

      const folder = worktreeFolderName(worktree.path);
      const branch = branchLabel(worktree);
      const projName = projectDisplayName(project);
      const hostLabel = projectHostLabel(project);
      const remote = isRemoteProject(project);
      const isRoot = worktree.path === project.repoRoot;
      const summary =
        activityByWorktreeKey?.[worktreeActivityKey(project.workspaceId, worktree.path)] ??
        (isActiveProject ? activityByWorktreePath[worktree.path] : undefined);

      const subActions: PaletteSubAction[] = [
        {
          id: `wt-open:${key}`,
          title: "Open worktree",
          icon: GitBranch,
          run: () => revealWorktreesAndSelect(worktree),
        },
      ];
      if (isActiveProject && onAddTerminalTab) {
        subActions.push({
          id: `wt-term:${key}`,
          title: "New terminal tab",
          icon: TerminalSquare,
          run: () => {
            // Adding the tab also selects its worktree. Selecting it first would open a tab of its
            // own in a worktree that has none.
            if (activityMode !== "worktrees") onSelectActivityMode("worktrees");
            onAddTerminalTab(undefined, worktree);
          },
        });
      }
      if (isActiveProject && onResetWorktreeAgentState) {
        subActions.push({
          id: `wt-reset:${key}`,
          title: "Reset agent state",
          icon: RefreshCw,
          keepsFocus: true,
          run: () => onResetWorktreeAgentState(worktree),
        });
      }
      if (!remote) {
        subActions.push({
          id: `wt-reveal:${key}`,
          title: revealLabel,
          icon: FolderOpen,
          keepsFocus: true,
          run: () => revealPathWithToast(worktree.path),
        });
      }
      subActions.push({
        id: `wt-copy:${key}`,
        title: remote ? "Copy remote path" : "Copy worktree path",
        icon: Copy,
        keepsFocus: true,
        run: () => copyPathWithToast(worktree.path, "Path"),
      });
      if (isActiveProject && onDeleteWorktree) {
        subActions.push({
          id: `wt-delete:${key}`,
          title: "Delete worktree…",
          icon: Trash2,
          destructive: true,
          enabled: !isRoot,
          disabledReason: isRoot ? "Root worktree cannot be deleted" : undefined,
          run: () => onDeleteWorktree(worktree),
        });
      }

      list.push({
        id: `wt:${key}`,
        mruKey: `wt:${key}`,
        kind: "worktree",
        section: "Worktrees",
        title: folder,
        subtitle: isActiveProject ? branch : `${projName} · ${branch}`,
        aliases: [projName, branch, worktree.path, ...(hostLabel ? [hostLabel] : [])],
        icon: GitBranch,
        badge: worktreeBadgeFromActivity(summary, hostLabel),
        run: () => revealWorktreesAndSelect(worktree),
        subActions,
      });
    };

    for (const wt of state.worktrees) {
      pushWorktreeItem(activeProject, wt, true);
    }
    for (const project of projects) {
      if (project.workspaceId === activeProject.workspaceId) continue;
      const otherWorktrees = inactiveProjectWorktrees[project.workspaceId] ?? [];
      for (const wt of otherWorktrees) {
        pushWorktreeItem(project, wt, false);
      }
    }

    // 3. Projects (non-active projects when multiple projects are registered, avoiding duplicate single-project rows)
    if (projects.length > 1) {
      for (const project of projects) {
        if (project.workspaceId === activeProject.workspaceId) continue;
        const projName = projectDisplayName(project);
        const hostLabel = projectHostLabel(project);
        const remote = isRemoteProject(project);
        const subActions: PaletteSubAction[] = [
          {
            id: `proj-open:${project.workspaceId}`,
            title: "Switch to project",
            icon: FolderGit2,
            run: () => revealWorktreesAndSelectProject(project),
          },
        ];
        if (onCreateWorktree) {
          subActions.push({
            id: `proj-add-wt:${project.workspaceId}`,
            title: "New worktree…",
            icon: Plus,
            enabled: canCreateWorktreeFor(project),
            disabledReason: !canCreateWorktreeFor(project) ? "Git worktrees unavailable for this project" : undefined,
            run: () => onCreateWorktree(project),
          });
        }
        if (onOpenHistory) {
          subActions.push({
            id: `proj-history:${project.workspaceId}`,
            title: "Past conversations…",
            icon: History,
            run: () => onOpenHistory(project),
          });
        }
        if (onManageDisk && !remote && project.gitRoot !== null) {
          subActions.push({
            id: `proj-disk:${project.workspaceId}`,
            title: "Manage worktree disk…",
            icon: HardDrive,
            run: () => onManageDisk(project),
          });
        }
        if (!remote) {
          subActions.push({
            id: `proj-reveal:${project.workspaceId}`,
            title: revealLabel,
            icon: FolderOpen,
            keepsFocus: true,
            run: () => revealPathWithToast(project.repoRoot),
          });
        }
        subActions.push({
          id: `proj-copy:${project.workspaceId}`,
          title: "Copy project path",
          icon: Copy,
          keepsFocus: true,
          run: () => copyPathWithToast(project.repoRoot, "Project path"),
        });
        if (onRemoveProject) {
          subActions.push({
            id: `proj-remove:${project.workspaceId}`,
            title: "Remove project…",
            icon: Trash2,
            destructive: true,
            run: () => onRemoveProject(project),
          });
        }

        list.push({
          id: `proj:${project.workspaceId}`,
          mruKey: `proj:${project.workspaceId}`,
          kind: "project",
          section: "Projects",
          title: projName,
          subtitle: hostLabel ? `${hostLabel} · ${project.repoRoot}` : project.repoRoot,
          aliases: [project.workspaceId, project.repoRoot, ...(hostLabel ? [hostLabel] : [])],
          icon: FolderGit2,
          badge: hostLabel ? { label: hostLabel, tone: "muted" } : undefined,
          run: () => revealWorktreesAndSelectProject(project),
          subActions,
        });
      }
    }

    // 4. Current Workspace Tabs
    state.layout.tabs.forEach((tab, tabIndex) => {
      const label = staticTabLabel(tab);
      const TabIcon = isTerminalTab(tab) ? TerminalSquare : AppWindow;
      const canSplit = Boolean(onOpenTabInSplit) && canOpenTabInSplit?.(tab.id) !== false;
      const hasTabsToRight = tabIndex < state.layout.tabs.length - 1;
      const hasOtherTabs = state.layout.tabs.length > 1;
      const subActions: PaletteSubAction[] = [
        {
          id: `tab-open:${tab.id}`,
          title: "Switch to tab",
          icon: TabIcon,
          run: () => revealWorktreesAndSelectTab(tab.id),
        },
      ];
      if (onOpenTabInSplit) {
        subActions.push({
          id: `tab-split:${tab.id}`,
          title: "Open in split right",
          icon: Columns2,
          shortcut: splitShortcutLabel,
          enabled: canSplit,
          disabledReason: !canSplit ? "Already open in this split" : undefined,
          run: () => {
            if (activityMode !== "worktrees") onSelectActivityMode("worktrees");
            onOpenTabInSplit(tab.id);
          },
        });
      }
      if (onToggleTabPin) {
        subActions.push({
          id: `tab-pin:${tab.id}`,
          title: tab.pinned ? "Unpin tab" : "Pin tab",
          icon: tab.pinned ? PinOff : Pin,
          keepsFocus: true,
          run: () => onToggleTabPin(tab.id, !tab.pinned),
        });
      }
      if (onRenameTab) {
        subActions.push({
          id: `tab-rename:${tab.id}`,
          title: "Rename tab…",
          icon: SquarePen,
          prompt: {
            title: "Rename tab",
            placeholder: "Enter tab name…",
            initialValue: label,
            submitLabel: "Rename",
            keepsFocus: true,
            onSubmit: (nextName) => onRenameTab(tab.id, nextName),
          },
        });
      }
      if (isTerminalTab(tab) && onRestartPane) {
        subActions.push({
          id: `tab-restart:${tab.id}`,
          title: "Restart pane",
          icon: RotateCcw,
          run: () => {
            revealWorktreesAndSelectTab(tab.id);
            onRestartPane(tab.id);
          },
        });
      }
      if (isTerminalTab(tab) && onResetTabAgentState) {
        subActions.push({
          id: `tab-reset-agent:${tab.id}`,
          title: "Reset agent state",
          icon: RefreshCw,
          keepsFocus: true,
          run: () => onResetTabAgentState(tab.id),
        });
      }
      if (onCloseTab) {
        subActions.push({
          id: `tab-close:${tab.id}`,
          title: "Close tab",
          icon: X,
          destructive: true,
          enabled: !tab.pinned,
          disabledReason: tab.pinned ? "Unpin tab first" : undefined,
          run: () => onCloseTab(tab.id),
        });
      }
      if (onCloseOtherTabs && hasOtherTabs) {
        subActions.push({
          id: `tab-close-others:${tab.id}`,
          title: "Close other tabs",
          icon: X,
          destructive: true,
          run: () => onCloseOtherTabs(tab.id),
        });
      }
      if (onCloseTabsToRight && hasTabsToRight) {
        subActions.push({
          id: `tab-close-right:${tab.id}`,
          title: "Close tabs to right",
          icon: X,
          destructive: true,
          run: () => onCloseTabsToRight(tab.id),
        });
      }

      list.push({
        id: `tab:${tab.id}`,
        mruKey: `tab:${activeProject.workspaceId}:${tab.id}`,
        kind: "tab",
        section: "Sessions / Tabs",
        title: label,
        badge: tab.pinned ? { label: "Pinned", tone: "muted" } : undefined,
        icon: TabIcon,
        run: () => revealWorktreesAndSelectTab(tab.id),
        secondaryAction: onOpenTabInSplit
          ? {
              label: "Split",
              ariaLabel: "Open in split",
              title: "Open in split (Alt+Enter)",
              enabled: canSplit,
              run: () => {
                if (activityMode !== "worktrees") onSelectActivityMode("worktrees");
                onOpenTabInSplit(tab.id);
              },
            }
          : undefined,
        subActions,
      });
    });

    // 5. Open Browser Tabs & Spaces (respecting advancedFeatures & private-tab boundary; private tabs never enter MRU)
    if (advancedFeatures) {
    const allowPrivateBrowserTabs = activityMode === "browser" && Boolean(activeBrowserTab?.private);
    const mruSet = new Set(browserMru);
    const orderedBrowserIds = [
      ...browserMru.filter((id) => Boolean(browserTabs[id])),
      ...Object.keys(browserTabs).filter((id) => !mruSet.has(id)),
    ];
    for (const browserId of orderedBrowserIds) {
      const bTab = browserTabs[browserId];
      if (!bTab) continue;
      if (bTab.private && !allowPrivateBrowserTabs) continue;
      const spaceName = browserSpaces[bTab.spaceId]?.name ?? DEFAULT_SPACE_NAME;
      const urlText = compactUrl(bTab.url);
      const title = bTab.title?.trim() || urlText || "Browser tab";
      const subActions: PaletteSubAction[] = [];
      if (onOpenBrowserFullscreen) {
        subActions.push({
          id: `browser-open:${browserId}`,
          title: "Open in Browser mode",
          icon: Globe,
          run: () => onOpenBrowserFullscreen(browserId),
        });
      }
      if (onOpenBrowserBeside) {
        subActions.push({
          id: `browser-split:${browserId}`,
          title: "Open beside terminal",
          icon: Columns2,
          shortcut: splitShortcutLabel,
          run: () => onOpenBrowserBeside(browserId),
        });
      }
      if (bTab.url) {
        subActions.push({
          id: `browser-copy-url:${browserId}`,
          title: "Copy URL",
          icon: Copy,
          keepsFocus: true,
          run: () => copyPathWithToast(bTab.url, "URL"),
        });
      }
      if (onCloseBrowserSession) {
        subActions.push({
          id: `browser-close:${browserId}`,
          title: "Close browser tab",
          icon: X,
          destructive: true,
          run: () => onCloseBrowserSession(browserId),
        });
      }

      list.push({
        id: `browser:${browserId}`,
        mruKey: bTab.private ? undefined : `browser:${browserId}`,
        kind: "browserTab",
        section: "Browser",
        title,
        subtitle: `${spaceName} · ${urlText}`,
        aliases: [bTab.url, spaceName, ...(bTab.worktreeTag?.label ? [bTab.worktreeTag.label] : [])],
        icon: Globe,
        badge: bTab.private
          ? { label: "Private", tone: "muted" }
          : bTab.section === "favorite"
            ? { label: "Favorite", tone: "muted" }
            : browserSplitAttachments[browserId]
              ? { label: "Split", tone: "working" }
              : undefined,
        run: () => onOpenBrowserFullscreen?.(browserId),
        secondaryAction: onOpenBrowserBeside
          ? {
              label: "Split",
              ariaLabel: `Open ${title} beside terminal`,
              title: "Open beside terminal (Alt+Enter)",
              enabled: true,
              run: () => onOpenBrowserBeside(browserId),
            }
          : undefined,
        subActions,
      });
    }

    const spaces = Object.values(browserSpaces).sort((a, b) => a.order - b.order);
    if (spaces.length > 1) {
      for (const space of spaces) {
        list.push({
          id: `browser-space:${space.id}`,
          kind: "browserSpace",
          section: "Browser",
          title: `Browser Space: ${space.name}`,
          subtitle: space.id === browserActiveSpaceId ? "Active space" : "Switch browser space",
          aliases: [space.name, "space", "browser"],
          icon: Layers,
          hideWhenEmpty: true,
          run: () => {
            browserStore.setActiveSpace(space.id);
            onSelectActivityMode("browser");
          },
        });
      }
    }
    }

    // 6. Remote Desktop Machines (paired hosts)
    const hosts = selectHostList(remoteHostState);
    for (const host of hosts) {
      const label = host.displayName || host.name;
      const session = rdSessions[host.hostId];
      const canConnect = host.online && host.authStatus === "paired" && host.grantScope === "machine";
      const statusBadge: PaletteBadge =
        session?.status === "connected"
          ? { label: "Connected", tone: "success", dot: "done" }
          : session?.status === "connecting"
            ? { label: "Connecting", tone: "warning", dot: "waiting" }
            : host.online
              ? { label: "Online", tone: "success", dot: "done" }
              : { label: "Offline", tone: "muted" };
      const subActions: PaletteSubAction[] = [];
      if (onOpenRemoteDesktop) {
        subActions.push({
          id: `rd-open:${host.hostId}`,
          title: "Open in Remote Desktop",
          icon: Monitor,
          run: () => onOpenRemoteDesktop(host.hostId, label),
        });
      }
      if (onOpenRemoteDesktopBeside) {
        subActions.push({
          id: `rd-split:${host.hostId}`,
          title: "Open beside terminal",
          icon: Columns2,
          shortcut: splitShortcutLabel,
          enabled: canConnect,
          disabledReason: !host.online ? "Machine is offline" : "Remote desktop permission required",
          run: () => onOpenRemoteDesktopBeside(host.hostId),
        });
      }
      subActions.push({
        id: `rd-settings:${host.hostId}`,
        title: "Remote machine settings…",
        icon: Settings,
        run: () =>
          onOpenSettings("remote", {
            page: "details",
            filter: "paired",
            machine: {
              kind: "pairedDaemon",
              hostId: host.hostId,
              generation: host.generation ?? "",
            },
          }),
      });

      list.push({
        id: `rd:${host.hostId}`,
        mruKey: `rd:${host.hostId}`,
        kind: "remoteMachine",
        section: "Remote Machines",
        title: label,
        subtitle: `${host.transport} · ${host.address}`,
        aliases: [host.name, host.hostId, host.address, host.transport, "remote desktop", "rd"],
        icon: Monitor,
        badge: statusBadge,
        run: () => onOpenRemoteDesktop?.(host.hostId, label),
        secondaryAction: onOpenRemoteDesktopBeside
          ? {
              label: "Split",
              ariaLabel: `Open ${label} beside terminal`,
              title: "Open beside terminal (Alt+Enter)",
              enabled: canConnect,
              run: () => onOpenRemoteDesktopBeside(host.hostId),
            }
          : undefined,
        subActions,
      });
    }

    // 7. Mail Commands Bridge (full Mail actions unified inside Cmd+K)
    if (mailBridge) {
      for (const mailCmd of mailBridge.commands) {
        const enabled = mailCmd.enabled ? mailCmd.enabled() : true;
        list.push({
          id: `mail:${mailCmd.id}`,
          kind: "mailCommand",
          section: "Mail",
          title: activityMode === "mail" ? mailCmd.label : `Mail: ${mailCmd.label}`,
          aliases: ["mail", "email", mailCmd.category, mailCmd.label],
          icon: Mail,
          shortcut: mailCmd.shortcut,
          enabled,
          disabledReason: !enabled ? mailCmd.disabledReason : undefined,
          hideWhenEmpty: activityMode !== "mail",
          run: () => {
            if (activityMode !== "mail") onOpenMail?.();
            mailCmd.handler();
          },
        });
      }
    }

    // 8. Settings — all 13 sections directly jumpable (`,` prefix or unified search)
    for (const section of SETTINGS_NAV_SECTIONS) {
      list.push({
        id: `settings:${section.id}`,
        kind: "setting",
        section: "Settings",
        title: `Settings: ${section.label}`,
        subtitle: `${section.group} · ${section.sub}`,
        aliases: [section.label, section.group, section.sub, ...section.keywords.split(/\s+/)],
        icon: Settings,
        hideWhenEmpty: true,
        run: () => onOpenSettings(section.id),
      });
    }

    // 9. Workflow Commands, Agents & Registry Actions
    const pushCommand = (
      item: Omit<PaletteItem, "kind" | "section"> & { commandId?: string },
    ) => {
      if (item.commandId) listedCommandIds.add(item.commandId);
      list.push({ ...item, kind: "command", section: "Commands" });
    };

    if (onCreateWorktree) {
      const enabled = canCreateWorktreeFor(activeProject);
      pushCommand({
        id: "cmd:worktree.create",
        commandId: "worktree.create",
        title: "New worktree…",
        subtitle: projects.length > 1 ? projectDisplayName(activeProject) : undefined,
        aliases: ["create worktree", "add worktree", "branch", projectDisplayName(activeProject)],
        icon: Plus,
        enabled,
        disabledReason: !enabled ? "Git worktrees unavailable for current project" : undefined,
        run: () => onCreateWorktree(activeProject),
      });
    }

    if (onAcknowledgeAllInbox && inboxItems.length > 0) {
      pushCommand({
        id: "cmd:attention.ackAll",
        commandId: "attention.ackAll",
        title: `Acknowledge all attention items (${inboxItems.length})`,
        aliases: ["clear inbox", "mark all read", "dismiss notifications"],
        icon: CheckCheck,
        keepsFocus: true,
        run: onAcknowledgeAllInbox,
      });
    }

    if (chatLaunchAvailable && onNewChat) {
      const chatAgents = orderChatAgents(
        chatSupportedAgents(agents.filter((agent) => agent.enabled !== false && agent.available !== false)),
        loadLastChatAgentId(),
        defaultAgentId,
      );
      chatAgents.forEach((agent, idx) => {
        const displayName = agent.name.charAt(0).toUpperCase() + agent.name.slice(1);
        pushCommand({
          id: `cmd:agent.chat.${agent.name}`,
          commandId: `agent.chat.${agent.name}`,
          title: `New chat: ${displayName}`,
          aliases: ["chat", "agent", agent.name, agent.command],
          icon: MessageSquare,
          hideWhenEmpty: idx > 0,
          run: () => {
            if (activityMode !== "worktrees") onSelectActivityMode("worktrees");
            onNewChat(agent);
          },
        });
      });
    }

    if (onLaunchAgent) {
      for (const agent of agents) {
        if (agent.enabled === false || agent.available === false) continue;
        const displayName = agent.name.charAt(0).toUpperCase() + agent.name.slice(1);
        pushCommand({
          id: `cmd:agent.launch.${agent.name}`,
          commandId: `agent.launch.${agent.name}`,
          title: `Launch ${displayName} in terminal`,
          aliases: ["agent", "run", agent.name, agent.command],
          icon: Bot,
          hideWhenEmpty: true,
          run: () => {
            if (activityMode !== "worktrees") onSelectActivityMode("worktrees");
            onLaunchAgent(agent);
          },
        });
      }
    }

    if (activeTab && activeLeafId && onSetPaneView) {
      if (resolvedActivePaneView === "chat") {
        pushCommand({
          id: "cmd:pane.viewTerminal",
          commandId: "pane.viewTerminal",
          title: "Switch focused pane to terminal view",
          aliases: ["terminal view", "pane view"],
          icon: TerminalSquare,
          run: () => {
            if (activityMode !== "worktrees") onSelectActivityMode("worktrees");
            onSetPaneView(activeTab.id, activeLeafId, "terminal");
          },
        });
      } else if (resolvedActivePaneView === "terminal" && canActivePaneChat) {
        pushCommand({
          id: "cmd:pane.viewChat",
          commandId: "pane.viewChat",
          title: "Switch focused pane to chat view",
          aliases: ["chat view", "pane view"],
          icon: MessageSquare,
          run: () => {
            if (activityMode !== "worktrees") onSelectActivityMode("worktrees");
            onSetPaneView(activeTab.id, activeLeafId, "chat");
          },
        });
      }
    }

    if (activeTab && activeLeafId && activeLeafCount > 1 && onDetachPaneToTab) {
      pushCommand({
        id: "cmd:pane.detachToTab",
        commandId: "pane.detachToTab",
        title: "Detach focused pane to new tab",
        aliases: ["pop out pane", "move pane to tab"],
        icon: AppWindow,
        run: () => {
          if (activityMode !== "worktrees") onSelectActivityMode("worktrees");
          onDetachPaneToTab(activeTab.id, activeLeafId);
        },
      });
    }

    if (onOpenHistory) {
      pushCommand({
        id: "cmd:project.history",
        commandId: "project.history",
        title: "Past conversations…",
        subtitle: projects.length > 1 ? projectDisplayName(activeProject) : undefined,
        aliases: ["history", "resume", "sessions", "search past", projectDisplayName(activeProject)],
        icon: History,
        run: () => onOpenHistory(activeProject),
      });
    }

    if (onRunWorkspaceAction && !isRemoteProject(activeProject) && workspaceActions.length > 0) {
      for (const action of workspaceActions) {
        const preview = formatWorkspaceActionCommand(action.command, action.args);
        const subtitle = action.description ? `${action.description} · ${preview}` : preview;
        list.push({
          id: `cmd:workspaceAction.${action.id}`,
          commandId: `workspaceAction.${action.id}`,
          kind: "command",
          section: "Workspace Actions",
          title: action.label,
          subtitle,
          aliases: [
            "action",
            "workspace action",
            action.id,
            action.category,
            action.command,
            ...action.args,
            ...(action.cwdRelative ? [action.cwdRelative] : []),
          ],
          icon: Play,
          badge: { label: actionCategoryLabel(action.category), tone: "muted" },
          run: () => {
            if (activityMode !== "worktrees") onSelectActivityMode("worktrees");
            onRunWorkspaceAction(action);
          },
        });
      }
    }

    if (onManageDisk && !isRemoteProject(activeProject) && activeProject.gitRoot !== null) {
      pushCommand({
        id: "cmd:project.manageDisk",
        commandId: "project.manageDisk",
        title: "Manage worktree disk…",
        subtitle: projectDisplayName(activeProject),
        aliases: ["disk", "cleanup", "prune"],
        icon: HardDrive,
        hideWhenEmpty: true,
        run: () => onManageDisk(activeProject),
      });
    }

    pushCommand({
      id: "cmd:project.copyPath",
      commandId: "project.copyPath",
      title: "Copy active project path",
      subtitle: activeProject.repoRoot,
      aliases: ["copy path", "pwd"],
      icon: Copy,
      hideWhenEmpty: true,
      keepsFocus: true,
      run: () => copyPathWithToast(activeProject.repoRoot, "Project path"),
    });

    if (!isRemoteProject(activeProject)) {
      pushCommand({
        id: "cmd:project.reveal",
        commandId: "project.reveal",
        title: `${revealLabel} (active project)`,
        subtitle: activeProject.repoRoot,
        aliases: ["finder", "explorer", "folder", "reveal"],
        icon: FolderOpen,
        hideWhenEmpty: true,
        keepsFocus: true,
        run: () => revealPathWithToast(activeProject.repoRoot),
      });
    }

    if (onNewWindow) {
      pushCommand({
        id: "cmd:window.new",
        commandId: "window.new",
        title: "New Window",
        shortcut: shortcutLabel("window.new", isMac, shortcutOverrides, shortcutPreset),
        icon: AppWindow,
        run: onNewWindow,
      });
    }
    if (onOpenMail) {
      pushCommand({
        id: "cmd:mail.open",
        commandId: "mail.open",
        title: "Open Mail",
        icon: Mail,
        run: onOpenMail,
      });
    }
    if (advancedFeatures && onSplitWithBrowser) {
      pushCommand({
        id: "cmd:pane.splitWithBrowser",
        commandId: "pane.splitWithBrowser",
        title: "Split right with browser",
        icon: Globe,
        run: () => {
          if (activityMode !== "worktrees") onSelectActivityMode("worktrees");
          onSplitWithBrowser();
        },
      });
    }
    if (onSplitWithRemoteDesktop) {
      pushCommand({
        id: "cmd:pane.splitWithRemoteDesktop",
        commandId: "pane.splitWithRemoteDesktop",
        title: "Split right with remote desktop",
        icon: Monitor,
        run: () => {
          if (activityMode !== "worktrees") onSelectActivityMode("worktrees");
          onSplitWithRemoteDesktop();
        },
      });
    }
    if (onSplitWithMail) {
      pushCommand({
        id: "cmd:pane.splitWithMail",
        commandId: "pane.splitWithMail",
        title: "Split right with mail",
        icon: Mail,
        run: () => {
          if (activityMode !== "worktrees") onSelectActivityMode("worktrees");
          onSplitWithMail();
        },
      });
    }
    if (onOpenResources) {
      pushCommand({
        id: "cmd:resources.open",
        commandId: "resources.open",
        title: "Open resource monitor",
        aliases: ["cpu", "memory", "processes", "system resources"],
        icon: Activity,
        hideWhenEmpty: true,
        run: onOpenResources,
      });
    }
    if (onOpenOnboarding) {
      pushCommand({
        id: "cmd:onboarding.open",
        commandId: "onboarding.open",
        title: "Open setup & onboarding…",
        aliases: ["wizard", "setup", "welcome"],
        icon: Sparkles,
        hideWhenEmpty: true,
        run: onOpenOnboarding,
      });
    }

    if (appearance) {
      pushCommand({
        id: "cmd:appearance.cycleTheme",
        commandId: "appearance.cycleTheme",
        title: "Cycle theme",
        shortcut: shortcutLabel("appearance.cycleTheme", isMac, shortcutOverrides, shortcutPreset),
        icon: Palette,
        hideWhenEmpty: true,
        keepsFocus: true,
        run: () => cycleAppearanceTheme(appearance.settings, appearance.updateSettings),
      });
      pushCommand({
        id: "cmd:appearance.openSettings",
        commandId: "appearance.openSettings",
        title: "Change appearance…",
        shortcut: shortcutLabel("appearance.openSettings", isMac, shortcutOverrides, shortcutPreset),
        icon: Palette,
        hideWhenEmpty: true,
        run: () => openAppearanceSurface(appearance.onOpen),
      });
      for (const theme of appearance.settings.customThemes) {
        pushCommand({
          id: `cmd:appearance.theme.${theme.id}`,
          commandId: `appearance.theme.${theme.id}`,
          title: `Theme: ${theme.name}`,
          icon: Palette,
          hideWhenEmpty: true,
          keepsFocus: true,
          run: () => {
            clearThemeDraftPreview();
            appearance.updateSettings({ activeCustomThemeId: theme.id, themeHalves: undefined });
          },
        });
      }
      pushCommand({
        id: "cmd:theme-picker.open",
        commandId: "theme-picker.open",
        title: "Browse & preview all themes…",
        aliases: ["theme", "dark", "light", "color"],
        icon: Sparkles,
        keepOpen: true,
        openThemesMode: true,
      });
    }

    if (shortcutHandlers) {
      for (const command of buildPaletteCommandsFromRegistry(resolved, { ...shortcutContext, isMac }, shortcutHandlers)) {
        if (listedCommandIds.has(command.id) || SELF_COMMAND_IDS.has(command.id)) continue;
        if (!appearance && command.id.startsWith("appearance.")) continue;
        pushCommand({
          id: `cmd:${command.id}`,
          commandId: command.id,
          title: command.title,
          icon: Keyboard,
          enabled: command.enabled,
          shortcut: command.shortcut,
          keepsFocus: command.keepsFocus,
          run: command.execute,
        });
      }
    }

    return list;
  }, [
    activeBrowserTab?.private,
    activeLeafCount,
    activeLeafId,
    activeProject,
    activeTab,
    activityByWorktreeKey,
    activityByWorktreePath,
    activityMode,
    advancedFeatures,
    agents,
    appearance,
    browserActiveSpaceId,
    browserMru,
    browserSpaces,
    browserSplitAttachments,
    browserTabs,
    canActivePaneChat,
    canOpenTabInSplit,
    chatLaunchAvailable,
    defaultAgentId,
    inactiveProjectWorktrees,
    inboxItems,
    isMac,
    mailBridge,
    onAcknowledgeAllInbox,
    onAcknowledgeInboxItem,
    onAddTerminalTab,
    onCloseBrowserSession,
    onCloseOtherTabs,
    onCloseTab,
    onCloseTabsToRight,
    onCreateWorktree,
    onDeleteWorktree,
    onDetachPaneToTab,
    onFocusInboxItem,
    onLaunchAgent,
    onManageDisk,
    onNewChat,
    onNewWindow,
    onOpenBrowserBeside,
    onOpenBrowserFullscreen,
    onOpenHistory,
    onOpenMail,
    onOpenOnboarding,
    onOpenRemoteDesktop,
    onOpenRemoteDesktopBeside,
    onOpenResources,
    onOpenSettings,
    onOpenTabInSplit,
    onRemoveProject,
    onRenameTab,
    onRunWorkspaceAction,
    onResetTabAgentState,
    onResetWorktreeAgentState,
    onRestartPane,
    onSelectActivityMode,
    onSetPaneView,
    onSplitWithBrowser,
    onSplitWithMail,
    onSplitWithRemoteDesktop,
    onToggleTabPin,
    projects,
    rdSessions,
    remoteHostState,
    resolved,
    resolvedActivePaneView,
    revealWorktreesAndSelect,
    revealWorktreesAndSelectProject,
    revealWorktreesAndSelectTab,
    shortcutContext,
    shortcutHandlers,
    shortcutOverrides,
    shortcutPreset,
    sessionStatus.sessions,
    sshHosts,
    state.layout.tabs,
    state.worktrees,
    workspaceActions,
  ]);

  return (
    <CommandPalette
      open={open}
      worktrees={state.worktrees}
      tabs={state.layout.tabs}
      onSelectWorktree={revealWorktreesAndSelect}
      onSelectTab={revealWorktreesAndSelectTab}
      appearance={appearance}
      items={items}
      mruKeys={mruKeys}
      activeKeys={activeKeys}
      onRecordMru={handleRecordMru}
      activeBrowserId={restorableBrowserId}
      placeholder="Jump to worktree, tab, browser, machine… (> commands, , settings)"
      onClose={onClose}
    />
  );
}
