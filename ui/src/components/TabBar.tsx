import { useDroppable } from "@dnd-kit/core";
import { SortableContext, horizontalListSortingStrategy } from "@dnd-kit/sortable";
import { Plus } from "lucide-react";
import React, { type ReactNode, useCallback, useEffect, useMemo, useRef, useState } from "react";
import { getCurrentWindow } from "@tauri-apps/api/window";

import type { ActivitySummary } from "../lib/activity";
import { useAdvancedFeatures } from "../lib/advancedFeatures";
import {
  accountProviderOf,
  formatAccountMenuLabel,
  useAgentAccountProfiles,
  type AgentAccountProfile,
} from "../lib/agentAccounts";
import { resolveAgentLogo } from "../lib/agentIcon";
import {
  newBrowserTabUrl,
  resolveSupportedBrowserProfileId,
  supportedBrowserProfiles,
  useBrowserSettings,
} from "../lib/browserSettings";
import { copyTextToClipboard } from "../lib/clipboard";
import { rolePaneLabel, useRolePaneTitles, type RolePane } from "../lib/rolePanes";
import type { SupervisorSessionOutcome } from "../lib/supervisorSession";
import type { RolePaneMenu } from "../state/useRolePanes";
import { toast } from "./ui/sonner";
import { openContextMenu, type NativeMenuCommand, type NativeMenuEntry, type NativeMenuPoint } from "../lib/contextMenu";
import { disambiguateFileTabLabels } from "../lib/fileTabLabels";
import { chatSupportedAgents, loadLastChatAgentId, orderChatAgents } from "../lib/paneChatPreferences";
import {
  requestSessionLifecycleAction,
  useSleepingSessionIds,
} from "../lib/sessionLifecycle";
import { isMacShortcutPlatform, shortcutAccelerator, shortcutLabel } from "../lib/shortcuts";
import { useShortcutOverrides } from "../lib/shortcutOverrides";
import * as tauriApi from "../lib/tauri";
import { isTerminalTab, type FileTab, type WorkspaceTab } from "../lib/types";
import type { TerminalTabDisplay } from "../state/tabDisplay";
import { SortableTab, type TabConnectionState } from "./tab-dnd/SortableTab";
import type { TabDropEdge } from "./tab-dnd/tabDragTypes";
import { IconButton } from "./ui/IconButton";
import { fileManagerActionLabel } from "./WorktreeList";
import { resolveMailLanguage } from "../mail/app/i18n/language";

/** A refused Stop or start says why; a stop the owner did not confirm says nothing. */
/** The role-pane menu items this change added, in the app's language. */
const TAB_COPY = {
  en: {
    hideTab: "Hide Tab",
    show: (label: string) => `Show ${label}`,
    stopSupervisor: "Stop Supervisor…",
    startSupervisor: "Start Supervisor",
  },
  ko: {
    hideTab: "탭 숨기기",
    show: (label: string) => `${label} 보이기`,
    stopSupervisor: "수퍼바이저 중지…",
    startSupervisor: "수퍼바이저 시작",
  },
} as const;

function reportSupervisorRefusal(outcome: SupervisorSessionOutcome | null): void {
  if (outcome && !outcome.ok) toast.error(outcome.error.message);
}

type TabBarProps = {
  groupId?: string;
  tabs: WorkspaceTab[];
  activeTabId: string;
  onActivate: (id: string) => void;
  onClose: (id: string) => void;
  onCloseOthers?: (id: string) => void;
  onCloseToRight?: (id: string) => void;
  onCloseToLeft?: (id: string) => void;
  onRenameTab?: (id: string, newLabel: string) => void;
  onTogglePin?: (id: string, pinned: boolean) => void;
  /** The pane the supervisor's hub launched that a tab shows, and whether its process runs. */
  rolePaneOfTab?: (tab: WorkspaceTab) => { readonly pane: RolePane; readonly running: boolean } | null;
  /** Hidden role panes to show again, and the owner's Stop and start of the supervisor. */
  rolePanes?: RolePaneMenu;
  onResetAgentState?: (tabId: string) => void;
  /** Restart the tab's pane process in place instead of tearing the session down. */
  onRestartPane?: (sessionId: string) => void;
  /**
   * Multi-window: moves a terminal tab to another window (`null` opens a new one). Only passed
   * when the multi-window shell is available, so the menu items stay hidden otherwise.
   */
  onMoveTabToWindow?: (tabId: string, targetLabel: string | null) => void;
  /** Labels of the other open windows, read each time the tab menu opens. */
  listOtherWindows?: () => Promise<string[]>;
  /** Session that the tab menu's Restart acts on. Defaults to the tab's own session. */
  sessionIdForLifecycle?: (tab: WorkspaceTab) => string | null;
  filePathsForTab?: (tab: FileTab) => { absolute: string; relative: string | null };
  onReloadFileTab?: (tabId: string) => void;
  onOpenFileExternally?: (tabId: string) => void;
  onRevealFileTab?: (tabId: string) => void;
  /** Terminal-pane split. Intentionally separate from whole-tab group split. */
  onSplitRight?: (tabId: string) => void;
  onSplitDown?: (tabId: string) => void;
  /**
   * Split a terminal tab's focused pane with a browser or a remote desktop surface instead of
   * another shell. Omitted where those surfaces cannot mount, which hides the menu items.
   */
  onSplitWithBrowser?: (tabId: string, direction: "horizontal" | "vertical") => void;
  onSplitWithRemoteDesktop?: (tabId: string, direction: "horizontal" | "vertical") => void;
  /** Splits a terminal tab's focused pane with the mail client. */
  onSplitWithMail?: (tabId: string, direction: "horizontal" | "vertical") => void;
  /** Whole-tab split, valid for terminal and browser tabs. */
  onMoveTabToSplit?: (tabId: string, edge: TabDropEdge) => void;
  onAdd: (shell?: string) => void;
  onAddBrowser?: (url?: string, profileId?: string) => void;
  /** Opens the picker of browser tabs on paired machines. */
  onAddRemoteBrowser?: () => void;
  onDuplicateBrowser?: (tabId: string, profileId?: string) => void;
  onOpenSettings?: () => void;
  agents?: Array<{ name: string; command: string; args: string; enabled?: boolean; available?: boolean }>;
  /** `accountId` is set only by the "choose account" launch: null is the default account. */
  onLaunchAgent?: (agent: { name: string; command: string; args: string }, accountId?: string | null) => void;
  /** False on remote (SSH/paired) projects where local account profiles cannot be applied. */
  accountLaunchAvailable?: boolean;
  /** Optional preloaded/injected saved account profiles; omits IPC loading when provided. */
  agentAccountProfiles?: readonly AgentAccountProfile[];
  /** Local-only: opens a new tab running `agent` with its pane in chat view. Omit to hide New Chat. */
  onNewChat?: (agent: { name: string; command: string; args: string }) => void;
  /** Local-only: splits the tab's focused pane with `agent` in chat view. Omit to hide Split Chat. */
  onSplitChat?: (tabId: string, direction: "horizontal" | "vertical", agent: { name: string; command: string; args: string }) => void;
  defaultAgentId?: string | null;
  actions?: ReactNode;
  showAdd?: boolean;
  leadingSpacer?: number;
  /** Non-tab content before the tabs, after `leadingSpacer`; kept out of window dragging. */
  leading?: ReactNode;
  unreadTabIds?: Record<string, boolean>;
  activityByTabId?: Record<string, ActivitySummary | undefined>;
  /** Tabs the supervisor typed into moments ago; they carry the eye. */
  supervisorActingTabIds?: Record<string, boolean>;
  connectionStateByTabId?: Record<string, TabConnectionState>;
  /** Resolved live text/tooltip per terminal tab; falls back to `tab.label` when absent. */
  tabDisplayById?: Record<string, TerminalTabDisplay | undefined>;
  /**
   * Platform of the host the tabs will run on (e.g. a remote/pair host). When provided it
   * outranks the local `getSystemPermissionsStatus().platform` for shell presets, so a
   * Windows target gets Windows profiles while driven from a macOS/Linux client.
   */
  targetHostPlatform?: string | null;
};

const WINDOWS_SHELL_OPTIONS = [
  { id: "new-terminal:pwsh", shell: "pwsh", label: "PowerShell" },
  { id: "new-terminal:powershell", shell: "powershell", label: "Windows PowerShell" },
  { id: "new-terminal:cmd", shell: "cmd", label: "Command Prompt" },
  { id: "new-terminal:wsl", shell: "wsl", label: "WSL" },
] as const;

/** Menu label for a desktop window label (`main` or `ws-<id>`). */
export function windowMenuLabel(label: string): string {
  return label === "main" ? "Main Window" : `Window ${label.replace(/^ws-/, "").slice(0, 6)}`;
}

/**
 * True when `label` is a label this app generates for `path` (the basename or a
 * trailing path suffix from disambiguation), as opposed to a user rename.
 */
function isGeneratedFileTabLabel(label: string, path: string): boolean {
  if (label === path) return true;
  const segments = path.split(/[/\\]/).filter((segment) => segment.length > 0);
  for (let count = 1; count <= segments.length; count++) {
    if (segments.slice(segments.length - count).join("/") === label) return true;
  }
  return false;
}

/**
 * Display labels for file tabs, derived from the file tabs currently in this strip so a
 * closed duplicate drops its sibling's disambiguation. User-renamed labels are kept.
 */
export function computeFileTabLabels(tabs: readonly WorkspaceTab[]): Record<string, string> {
  const result: Record<string, string> = {};
  const generated: FileTab[] = [];
  for (const tab of tabs) {
    if (tab.kind !== "file") continue;
    if (tab.customLabel !== undefined) result[tab.id] = tab.customLabel;
    else if (isGeneratedFileTabLabel(tab.label, tab.path)) generated.push(tab);
    else result[tab.id] = tab.label;
  }
  const labels = disambiguateFileTabLabels(generated.map((tab) => tab.path));
  generated.forEach((tab, index) => {
    result[tab.id] = labels[index]!;
  });
  return result;
}

export function TabBar({
  groupId = "group-default",
  tabs,
  activeTabId,
  onActivate,
  onClose,
  onCloseOthers,
  onCloseToRight,
  onCloseToLeft,
  onRenameTab,
  onTogglePin,
  rolePaneOfTab,
  rolePanes,
  onResetAgentState,
  onRestartPane,
  onMoveTabToWindow,
  listOtherWindows,
  sessionIdForLifecycle,
  filePathsForTab,
  onReloadFileTab,
  onOpenFileExternally,
  onRevealFileTab,
  onSplitRight,
  onSplitDown,
  onSplitWithBrowser,
  onSplitWithRemoteDesktop,
  onSplitWithMail,
  onMoveTabToSplit,
  onAdd,
  onAddBrowser,
  onAddRemoteBrowser,
  onDuplicateBrowser,
  onOpenSettings,
  agents,
  onLaunchAgent,
  accountLaunchAvailable = true,
  agentAccountProfiles,
  onNewChat,
  onSplitChat,
  defaultAgentId,
  actions,
  showAdd = true,
  leadingSpacer = 0,
  leading,
  unreadTabIds,
  activityByTabId,
  supervisorActingTabIds,
  connectionStateByTabId,
  tabDisplayById,
  targetHostPlatform,
}: TabBarProps) {
  const [renamingTabId, setRenamingTabId] = useState<string | null>(null);
  const [renameValue, setRenameValue] = useState("");
  const renameCancelledRef = useRef(false);
  const fileTabLabelById = useMemo(() => computeFileTabLabels(tabs), [tabs]);
  const addButtonRef = useRef<HTMLDivElement>(null);
  const tablistRef = useRef<HTMLDivElement>(null);
  const menuUnlistenRef = useRef<(() => void) | null>(null);
  const [hostPlatform, setHostPlatform] = useState<string | null>(null);
  const isMac = isMacShortcutPlatform();
  const { overrides: shortcutOverrides } = useShortcutOverrides();
  const newTerminalChord = shortcutLabel("tab.newTerminal", isMac, shortcutOverrides);
  // The shell profile menu follows the HOST platform reported by the backend, never
  // the browser OS: the mobile app can drive a host of a different platform.
  // A caller-supplied target host platform (the host the tabs will actually run on)
  // outranks the local one so presets match the target, not the client.
  const effectivePlatform = targetHostPlatform ?? hostPlatform;
  const isWindows = effectivePlatform === "windows";
  const { settings: browserSettings } = useBrowserSettings();
  const advancedFeatures = useAdvancedFeatures();
  // Hidden entry point only: the tab.newBrowser shortcut stays bound in App.
  const offerBrowser = Boolean(onAddBrowser) && advancedFeatures;
  const sleepingSessionIds = useSleepingSessionIds();
  const hasAccountBackedAgent = useMemo(
    () =>
      (agents ?? []).some(
        (agent) => agent.enabled !== false && agent.available !== false && accountProviderOf(agent.name) !== null,
      ),
    [agents],
  );
  const loadedAccountProfiles = useAgentAccountProfiles(
    agentAccountProfiles === undefined && accountLaunchAvailable && Boolean(onLaunchAgent) && hasAccountBackedAgent,
  );
  const effectiveAccountProfiles = agentAccountProfiles ?? loadedAccountProfiles;

  useEffect(() => {
    if (renamingTabId && !tabs.some((tab) => tab.id === renamingTabId)) setRenamingTabId(null);
  }, [renamingTabId, tabs]);

  // The strip scrolls horizontally with its scrollbar hidden, so a tab activated from outside
  // the strip (shortcut, CLI, a newly opened tab) could stay scrolled out of view: macOS run
  // 42579681577 showed a Chromium tab active in the pane but absent from the visible strip.
  // Only the strip itself is scrolled; scrollIntoView would also move scrollable ancestors.
  useEffect(() => {
    const tablist = tablistRef.current;
    const activeTab = tablist?.querySelector<HTMLElement>('[role="tab"][aria-selected="true"]');
    if (!tablist || !activeTab) return;
    const strip = tablist.getBoundingClientRect();
    const tab = activeTab.getBoundingClientRect();
    if (tab.left < strip.left) tablist.scrollLeft -= strip.left - tab.left;
    else if (tab.right > strip.right) tablist.scrollLeft += tab.right - strip.right;
  }, [activeTabId, tabs.length]);

  const contextMenuSeqRef = useRef(0);
  const unmountedRef = useRef(false);

  useEffect(() => {
    unmountedRef.current = false;
    return () => {
      unmountedRef.current = true;
      contextMenuSeqRef.current += 1;
      menuUnlistenRef.current?.();
      menuUnlistenRef.current = null;
    };
  }, []);

  useEffect(() => {
    let cancelled = false;
    // The IPC binding may be unavailable or partial (missing export, non-function, sync throw),
    // and tab-bar rendering must never break over it. Deferring the call into the promise chain
    // routes any such failure into the catch below. The platform only picks which shell presets
    // the menu offers, so an unknown platform falls back to the non-Windows list.
    void Promise.resolve()
      .then(() => {
        try {
          if (
            typeof window !== "undefined" &&
            "__TAURI_INTERNALS__" in window &&
            typeof tauriApi.getHostPlatformFromBackend === "function"
          ) {
            return tauriApi.getHostPlatformFromBackend();
          }
        } catch {
          // Partial mocks in tests may only expose getSystemPermissionsStatus.
        }
        return tauriApi.getSystemPermissionsStatus().then((status) => status?.platform ?? null);
      })
      .then((platform) => {
        if (!cancelled) setHostPlatform(platform ?? null);
      })
      .catch(() => {
        if (!cancelled) setHostPlatform(null);
      });
    return () => {
      cancelled = true;
    };
  }, []);

  const chatAgents = useCallback(
    () =>
      orderChatAgents(
        chatSupportedAgents((agents ?? []).filter((agent) => agent.enabled !== false && agent.available !== false)),
        loadLastChatAgentId(),
        defaultAgentId,
      ),
    [agents, defaultAgentId],
  );

  const openMenu = useCallback((
    command: NativeMenuCommand,
    items: NativeMenuEntry[],
    position: NativeMenuPoint,
    actions: Record<string, () => void>,
    onError?: () => void,
    ariaLabel = "Tab actions",
  ) => {
    menuUnlistenRef.current?.();
    const controller = new AbortController();
    menuUnlistenRef.current = () => controller.abort();
    void openContextMenu(command, items, position, (id) => {
      menuUnlistenRef.current?.();
      menuUnlistenRef.current = null;
      actions[id]?.();
    }, { signal: controller.signal, ariaLabel })
      .catch((error: unknown) => {
        console.warn("Could not open native tab menu", error);
        onError?.();
      });
  }, []);

  // A role pane's tab shows the readable name the hub's session list gives its channel, once known.
  useRolePaneTitles();
  const roleTabText = (tab: WorkspaceTab): string | undefined => {
    if (isTerminalTab(tab) && tab.customLabel) return undefined;
    const rolePane = rolePaneOfTab?.(tab);
    if (!rolePane || rolePane.pane.role === "supervisor" || !rolePane.pane.name) return undefined;
    // Only a readable name the session list gave replaces the tab's own label.
    const readable = rolePaneLabel(rolePane.pane);
    return readable !== rolePane.pane.name ? readable : undefined;
  };

  const openNewTabMenuAt = useCallback((position: NativeMenuPoint, onError?: () => void) => {
    const language = resolveMailLanguage();
    contextMenuSeqRef.current += 1;
    const newTerminalShortcut = shortcutAccelerator("tab.newTerminal", isMac, shortcutOverrides);
    const items: NativeMenuEntry[] = [
      {
        kind: "item",
        id: "new-terminal",
        label: "New Terminal",
        icon: "terminal",
        ...(newTerminalShortcut ? { shortcut: newTerminalShortcut } : {}),
      },
    ];
    const actions: Record<string, () => void> = {
      "new-terminal": () => onAdd(),
      "agent-settings": () => onOpenSettings?.(),
    };
    if (isWindows) {
      items.push({
        kind: "submenu",
        label: "New Terminal Profile",
        items: WINDOWS_SHELL_OPTIONS.map((option) => ({
          kind: "item",
          id: option.id,
          label: option.label,
          icon: "terminal",
        })),
      });
      for (const option of WINDOWS_SHELL_OPTIONS) {
        actions[option.id] = () => onAdd(option.shell);
      }
    }
    const newChatAgents = onNewChat ? chatAgents() : [];
    const newChatShortcut = shortcutAccelerator("tab.newChat", isMac, shortcutOverrides);
    if (newChatAgents.length === 1) {
      const onlyAgent = newChatAgents[0]!;
      const label = onlyAgent.name.charAt(0).toUpperCase() + onlyAgent.name.slice(1);
      const id = `new-chat:${onlyAgent.name}`;
      items.push({
        kind: "item",
        id,
        label: `New Chat (${label})`,
        icon: resolveAgentLogo(onlyAgent.name) ? `agent:${onlyAgent.name}` : "chat",
        ...(newChatShortcut ? { shortcut: newChatShortcut } : {}),
      });
      actions[id] = () => onNewChat?.(onlyAgent);
    } else if (newChatAgents.length > 1) {
      items.push({
        kind: "submenu",
        label: "New Chat",
        items: newChatAgents.map((agent, index) => ({
          kind: "item" as const,
          id: `new-chat:${agent.name}`,
          label: agent.name.charAt(0).toUpperCase() + agent.name.slice(1),
          icon: resolveAgentLogo(agent.name) ? `agent:${agent.name}` : "chat",
          ...(index === 0 && newChatShortcut ? { shortcut: newChatShortcut } : {}),
        })),
      });
      for (const agent of newChatAgents) {
        actions[`new-chat:${agent.name}`] = () => onNewChat?.(agent);
      }
    }
    if (offerBrowser && onAddBrowser) {
      const profiles = supportedBrowserProfiles(browserSettings);
      const defaultProfileId = resolveSupportedBrowserProfileId(
        browserSettings.defaultProfileId,
        browserSettings,
      );
      const newBrowserShortcut = shortcutAccelerator("tab.newBrowser", isMac, shortcutOverrides);
      items.push({
        kind: "item",
        id: "new-browser",
        label: "New Browser Tab",
        icon: defaultProfileId === "private" ? "browser-private" : "browser",
        ...(newBrowserShortcut ? { shortcut: newBrowserShortcut } : {}),
      });
      actions["new-browser"] = () => onAddBrowser(newBrowserTabUrl(browserSettings), defaultProfileId);

      if (profiles.length === 2) {
        const secondary = profiles.find((profile) => profile.id !== defaultProfileId) ?? profiles[1];
        if (secondary) {
          const id = `new-browser-profile:${secondary.id}`;
          items.push({
            kind: "item",
            id,
            label: `New ${secondary.name} Browser Tab`,
            icon: secondary.id === "private" ? "browser-private" : "browser",
          });
          actions[id] = () => onAddBrowser(newBrowserTabUrl(browserSettings), secondary.id);
        }
      } else if (profiles.length >= 3) {
        items.push({
          kind: "submenu",
          label: "New Browser Profile",
          items: profiles.map((profile) => ({
            kind: "item" as const,
            id: `new-browser-profile:${profile.id}`,
            label:
              profile.id === defaultProfileId && profile.name.trim().toLowerCase() !== "default"
                ? `${profile.name} (Default)`
                : profile.name,
            icon: profile.id === "private" ? "browser-private" : "browser",
          })),
        });
        for (const profile of profiles) {
          // Always pass the explicit profile ID so an active Browser Space's profile does not
          // override the user's explicit selection when picking the default profile.
          actions[`new-browser-profile:${profile.id}`] = () =>
            onAddBrowser(newBrowserTabUrl(browserSettings), profile.id);
        }
      }
    }
    if (advancedFeatures && onAddRemoteBrowser) {
      items.push({
        kind: "item",
        id: "remote-browser",
        label: "Browser Tab on Another Machine…",
        icon: "browser",
      });
      actions["remote-browser"] = () => onAddRemoteBrowser();
    }
    const launchable = (agents ?? []).filter(
      (agent) => agent.enabled !== false && agent.available !== false,
    );
    const defaultIndex = launchable.findIndex(
      (agent) => defaultAgentId && defaultAgentId !== "none" && agent.name === defaultAgentId,
    );
    if (defaultIndex > 0) {
      const [selected] = launchable.splice(defaultIndex, 1);
      launchable.unshift(selected);
    }
    if (launchable.length > 0 && onLaunchAgent) {
      items.push({ kind: "separator" });
      items.push({
        kind: "item",
        id: "section:agents",
        label: "Agents",
        enabled: false,
      });
      for (const agent of launchable) {
        const base = agent.name.charAt(0).toUpperCase() + agent.name.slice(1);
        const isDefault = Boolean(
          defaultAgentId && defaultAgentId !== "none" && agent.name === defaultAgentId,
        );
        items.push({
          kind: "item",
          id: `agent:${agent.name}`,
          label: isDefault ? `${base} (Default)` : base,
          icon: resolveAgentLogo(agent.name) ? `agent:${agent.name}` : "terminal",
        });
        actions[`agent:${agent.name}`] = () => onLaunchAgent(agent);
      }
      if (accountLaunchAvailable && effectiveAccountProfiles.length > 0) {
        const nowMs = Date.now();
        const accountItems: NativeMenuEntry[] = [];
        for (const agent of launchable) {
          const provider = accountProviderOf(agent.name);
          if (!provider) continue;
          const matching = effectiveAccountProfiles.filter((profile) => profile.provider === provider);
          if (matching.length === 0) continue;
          const base = agent.name.charAt(0).toUpperCase() + agent.name.slice(1);
          for (const profile of matching) {
            const id = `agent-account:${agent.name}:${profile.id}`;
            accountItems.push({
              kind: "item",
              id,
              label: formatAccountMenuLabel(base, profile, nowMs),
              icon: `agent:${agent.name}`,
            });
            actions[id] = () => onLaunchAgent(agent, profile.id);
          }
        }
        if (accountItems.length > 0) {
          items.push({
            kind: "submenu",
            label: "Launch with Account",
            items: accountItems,
          });
        }
      }
    }
    if (rolePanes && rolePanes.hidden.length > 0) {
      items.push({ kind: "separator" });
      for (const hidden of rolePanes.hidden) {
        const id = `show-role-pane:${hidden.key}`;
        items.push({ kind: "item", id, label: TAB_COPY[language].show(hidden.label), icon: "terminal" });
        actions[id] = () => {
          void rolePanes.reopen(hidden.key);
        };
      }
    }
    if (onOpenSettings) {
      items.push({ kind: "separator" });
      items.push({
        kind: "item",
        id: "agent-settings",
        label: "Agent Settings…",
        icon: "menu-settings",
      });
    }
    openMenu("cmd_native_new_tab_menu", items, position, actions, onError, "New tab actions");
  }, [rolePanes, accountLaunchAvailable, advancedFeatures, agents, browserSettings, chatAgents, defaultAgentId, effectiveAccountProfiles, isMac, isWindows, offerBrowser, onAdd, onAddBrowser, onAddRemoteBrowser, onLaunchAgent, onNewChat, onOpenSettings, openMenu, shortcutOverrides]);

  const handleNewTabClick = () => {
    const rect = addButtonRef.current?.getBoundingClientRect();
    const position = rect
      ? { x: rect.left, y: rect.bottom + 4 }
      : { x: 0, y: 0 };
    // Fall back to opening a terminal directly if the native popup menu cannot open, so `+` never fails silently.
    openNewTabMenuAt(position, () => onAdd());
  };

  const handleStartRename = useCallback((tab: WorkspaceTab) => {
    if (!onRenameTab) return;
    renameCancelledRef.current = false;
    setRenamingTabId(tab.id);
    setRenameValue(
      (isTerminalTab(tab) && tab.customLabel) || tabDisplayById?.[tab.id]?.text || fileTabLabelById[tab.id] || tab.label,
    );
  }, [onRenameTab, tabDisplayById, fileTabLabelById]);

  const openTabContextMenuAt = useCallback((position: NativeMenuPoint, tab: WorkspaceTab) => {
    const language = resolveMailLanguage();
    const seq = ++contextMenuSeqRef.current;
    menuUnlistenRef.current?.();
    const index = tabs.findIndex((candidate) => candidate.id === tab.id);
    const hasTabsToRight = index >= 0 && index < tabs.length - 1;
    const hasTabsToLeft = index > 0;
    const hasOtherTabs = tabs.length > 1;
    const canSplitTerminal = isTerminalTab(tab);
    const items: NativeMenuEntry[] = [];
    const actions: Record<string, () => void> = {};
    if (tab.kind === "browser" && onDuplicateBrowser) {
      const profiles = supportedBrowserProfiles(browserSettings);
      const currentProfileId = resolveSupportedBrowserProfileId(tab.profileId, browserSettings);
      items.push({
        kind: "submenu",
        label: "Duplicate Browser Tab",
        items: profiles.map((profile) => ({
          kind: "item" as const,
          id: `duplicate:${profile.id}`,
          label: profile.id === currentProfileId ? `${profile.name} (Current)` : profile.name,
        })),
      });
      for (const profile of profiles) {
        actions[`duplicate:${profile.id}`] = () => onDuplicateBrowser(tab.id, profile.id);
      }
    }
    if (onSplitRight) {
      items.push({
        kind: "item",
        id: "split-right",
        label: "Split Terminal Right",
        enabled: canSplitTerminal,
      });
      actions["split-right"] = () => onSplitRight(tab.id);
    }
    if (onSplitDown) {
      items.push({
        kind: "item",
        id: "split-down",
        label: "Split Terminal Down",
        enabled: canSplitTerminal,
      });
      actions["split-down"] = () => onSplitDown(tab.id);
    }
    // Browser and remote desktop panes attach to a terminal tab only: they need a shell pane to
    // sit beside, and their own tabs already offer "move into split".
    if (advancedFeatures && onSplitWithBrowser && canSplitTerminal) {
      items.push({
        kind: "submenu",
        label: "Split With Browser",
        items: [
          { kind: "item", id: "split-browser-right", label: "Right" },
          { kind: "item", id: "split-browser-down", label: "Down" },
        ],
      });
      actions["split-browser-right"] = () => onSplitWithBrowser(tab.id, "horizontal");
      actions["split-browser-down"] = () => onSplitWithBrowser(tab.id, "vertical");
    }
    if (onSplitWithRemoteDesktop && canSplitTerminal) {
      items.push({
        kind: "submenu",
        label: "Split With Remote Desktop",
        items: [
          { kind: "item", id: "split-rd-right", label: "Right" },
          { kind: "item", id: "split-rd-down", label: "Down" },
        ],
      });
      actions["split-rd-right"] = () => onSplitWithRemoteDesktop(tab.id, "horizontal");
      actions["split-rd-down"] = () => onSplitWithRemoteDesktop(tab.id, "vertical");
    }
    if (onSplitWithMail && canSplitTerminal) {
      items.push({
        kind: "submenu",
        label: "Split With Mail",
        items: [
          { kind: "item", id: "split-mail-right", label: "Right" },
          { kind: "item", id: "split-mail-down", label: "Down" },
        ],
      });
      actions["split-mail-right"] = () => onSplitWithMail(tab.id, "horizontal");
      actions["split-mail-down"] = () => onSplitWithMail(tab.id, "vertical");
    }
    const splitChatAgents = onSplitChat && canSplitTerminal ? chatAgents() : [];
    if (onSplitChat && splitChatAgents.length > 0) {
      const splits: Array<["horizontal" | "vertical", string, string]> = [
        ["horizontal", "right", "Split Chat Right"],
        ["vertical", "down", "Split Chat Down"],
      ];
      for (const [direction, edge, label] of splits) {
        items.push({
          kind: "submenu",
          label,
          items: splitChatAgents.map((agent) => ({
            kind: "item" as const,
            id: `split-chat-${edge}:${agent.name}`,
            label: agent.name.charAt(0).toUpperCase() + agent.name.slice(1),
            icon: `agent:${agent.name}`,
          })),
        });
        for (const agent of splitChatAgents) {
          actions[`split-chat-${edge}:${agent.name}`] = () => onSplitChat(tab.id, direction, agent);
        }
      }
    }
    if (onMoveTabToSplit) {
      items.push({ kind: "separator" });
      const edges: Array<[TabDropEdge, string]> = [
        ["right", "Move Tab to Split Right"],
        ["bottom", "Move Tab to Split Down"],
        ["left", "Move Tab to Split Left"],
        ["top", "Move Tab to Split Up"],
      ];
      for (const [edge, label] of edges) {
        items.push({ kind: "item", id: `move:${edge}`, label });
        actions[`move:${edge}`] = () => onMoveTabToSplit(tab.id, edge);
      }
    }
    if (tab.kind === "file") {
      const filePaths = filePathsForTab ? filePathsForTab(tab) : null;
      const fileItems: NativeMenuEntry[] = [];
      if (filePaths) {
        fileItems.push({ kind: "item", id: "copy-path", label: "Copy Path" });
        actions["copy-path"] = () => {
          void copyTextToClipboard(filePaths.absolute);
        };
        fileItems.push({
          kind: "item",
          id: "copy-relative-path",
          label: "Copy Relative Path",
          enabled: filePaths.relative !== null,
        });
        if (filePaths.relative !== null) {
          actions["copy-relative-path"] = () => {
            void copyTextToClipboard(filePaths.relative!);
          };
        }
      }
      if (onRevealFileTab) {
        fileItems.push({
          kind: "item",
          id: "reveal",
          label: fileManagerActionLabel(),
        });
        actions["reveal"] = () => onRevealFileTab(tab.id);
      }
      if (onOpenFileExternally) {
        fileItems.push({
          kind: "item",
          id: "open-externally",
          label: "Open Externally",
        });
        actions["open-externally"] = () => onOpenFileExternally(tab.id);
      }
      if (onReloadFileTab) {
        fileItems.push({
          kind: "item",
          id: "reload",
          label: "Reload",
        });
        actions["reload"] = () => onReloadFileTab(tab.id);
      }
      if (fileItems.length > 0) {
        items.push({ kind: "separator" });
        items.push(...fileItems);
      }
    }
    items.push({ kind: "separator" });
    if (onTogglePin) {
      items.push({ kind: "item", id: "pin", label: tab.pinned ? "Unpin Tab" : "Pin Tab" });
      actions["pin"] = () => onTogglePin(tab.id, !tab.pinned);
    }
    if (onRenameTab) {
      items.push({ kind: "item", id: "rename", label: "Rename Tab" });
      actions["rename"] = () => handleStartRename(tab);
    }
    // A role pane's agent state is the hub's: a reset is never offered for it (the daemon leaves it
    // alone anyway).
    const rolePane = rolePaneOfTab?.(tab) ?? null;
    if (canSplitTerminal && onResetAgentState && !rolePane) {
      items.push({ kind: "item", id: "reset-agent-state", label: "Reset Agent State", icon: "refresh" });
      actions["reset-agent-state"] = () => onResetAgentState(tab.id);
    }
    if (rolePane?.pane.role === "supervisor" && rolePanes) {
      items.push({ kind: "separator" });
      if (rolePane.running) {
        items.push({ kind: "item", id: "stop-supervisor", label: TAB_COPY[language].stopSupervisor, destructive: true });
        actions["stop-supervisor"] = () => {
          void rolePanes.stopSupervisor().then(reportSupervisorRefusal);
        };
      } else {
        items.push({ kind: "item", id: "start-supervisor", label: TAB_COPY[language].startSupervisor });
        actions["start-supervisor"] = () => {
          void rolePanes.startSupervisor().then(reportSupervisorRefusal);
        };
      }
    }
    // The hub restarts its own panes; a restart from here would end the process it runs.
    if (isTerminalTab(tab) && !rolePane) {
      const lifecycleSessionId = sessionIdForLifecycle?.(tab) ?? tab.sessionId;
      items.push({ kind: "separator" });
      items.push({ kind: "item", id: "restart-session", label: onRestartPane ? "Restart Pane" : "Restart Session" });
      actions["restart-session"] = () => {
        onActivate(tab.id);
        // Restarting in place keeps the tab, pane and session; the lifecycle path destroys them.
        if (onRestartPane) onRestartPane(lifecycleSessionId);
        else requestSessionLifecycleAction("restart", lifecycleSessionId);
      };
    }
    items.push({ kind: "separator" });
    // A role pane's tab only hides: its process keeps running and it opens again from "+".
    // A pinned role pane (adoption pins the supervisor's) can still be hidden: nothing is lost.
    const closable = !tab.pinned || rolePane !== null;
    items.push({ kind: "item", id: "close", label: rolePane ? TAB_COPY[language].hideTab : "Close Tab", enabled: closable, destructive: !rolePane });
    actions["close"] = () => {
      if (closable) onClose(tab.id);
    };
    if (onCloseOthers) {
      items.push({ kind: "item", id: "close-others", label: "Close Other Tabs", enabled: hasOtherTabs });
      actions["close-others"] = () => onCloseOthers(tab.id);
    }
    if (onCloseToRight) {
      items.push({ kind: "item", id: "close-right", label: "Close Tabs to Right", enabled: hasTabsToRight });
      actions["close-right"] = () => onCloseToRight(tab.id);
    }
    if (onCloseToLeft) {
      items.push({ kind: "item", id: "close-left", label: "Close Tabs to Left", enabled: hasTabsToLeft });
      actions["close-left"] = () => onCloseToLeft(tab.id);
    }
    if (!(onMoveTabToWindow && isTerminalTab(tab))) {
      openMenu("cmd_native_tab_context_menu", items, position, actions);
      return;
    }
    // The move entries sit above the close group; the window list is read when the menu opens so
    // a window opened or closed since the last menu is reflected.
    const closeIndex = items.findIndex((entry) => entry.kind === "item" && entry.id === "close");
    const insertAt = closeIndex < 0 ? items.length : closeIndex;
    const openWithWindows = (otherWindows: string[]) => {
      if (unmountedRef.current || contextMenuSeqRef.current !== seq) return;
      const moveItems: NativeMenuEntry[] = [{ kind: "item", id: "move-window:new", label: "Move to New Window" }];
      actions["move-window:new"] = () => onMoveTabToWindow(tab.id, null);
      if (otherWindows.length > 0) {
        moveItems.push({
          kind: "submenu",
          label: "Move to Window",
          items: otherWindows.map((label) => ({
            kind: "item" as const,
            id: `move-window:${label}`,
            label: windowMenuLabel(label),
          })),
        });
        for (const label of otherWindows) actions[`move-window:${label}`] = () => onMoveTabToWindow(tab.id, label);
      }
      moveItems.push({ kind: "separator" });
      const withMove = [...items.slice(0, insertAt), ...moveItems, ...items.slice(insertAt)];
      openMenu("cmd_native_tab_context_menu", withMove, position, actions);
    };
    if (!listOtherWindows) {
      openWithWindows([]);
      return;
    }
    void listOtherWindows().catch(() => [] as string[]).then(openWithWindows);
  }, [advancedFeatures, browserSettings, tabs, handleStartRename, onActivate, onClose, onCloseOthers, onCloseToLeft, onCloseToRight, onDuplicateBrowser, onMoveTabToSplit, onMoveTabToWindow, listOtherWindows, onResetAgentState, onRestartPane, onSplitDown, onSplitRight, onSplitWithBrowser, onSplitWithRemoteDesktop, onSplitWithMail, onSplitChat, chatAgents, onTogglePin, rolePaneOfTab, rolePanes, openMenu, sessionIdForLifecycle, filePathsForTab, onReloadFileTab, onOpenFileExternally, onRevealFileTab]);

  const handleContextMenu = useCallback((event: React.MouseEvent, tab: WorkspaceTab) => {
    event.preventDefault();
    event.stopPropagation();
    openTabContextMenuAt({ x: event.clientX, y: event.clientY }, tab);
  }, [openTabContextMenuAt]);

  const handleTabStripContextMenu = useCallback((event: React.MouseEvent<HTMLDivElement>) => {
    if (!showAdd || event.defaultPrevented) return;
    if (
      event.target instanceof Element &&
      (event.target.closest('[role="tab"]') ||
        event.target.closest('[role="button"]') ||
        event.target.closest("button") ||
        event.target.closest("a") ||
        event.target.closest(".no-drag") ||
        event.target.closest("input"))
    ) {
      return;
    }
    event.preventDefault();
    openNewTabMenuAt({ x: event.clientX, y: event.clientY });
  }, [openNewTabMenuAt, showAdd]);

  const handleCommitRename = useCallback((tabId: string) => {
    const cancelled = renameCancelledRef.current;
    renameCancelledRef.current = false;
    if (!cancelled) {
      const label = renameValue.trim();
      if (label) onRenameTab?.(tabId, label);
    }
    setRenamingTabId(null);
  }, [onRenameTab, renameValue]);

  const handleCancelRename = useCallback(() => {
    renameCancelledRef.current = true;
  }, []);

  const startWindowDrag = (event: React.PointerEvent<HTMLElement>) => {
    if (event.button !== 0) return;
    if (
      event.target instanceof Element &&
      (event.target.closest(".no-drag") ||
        event.target.closest('[role="tab"]') ||
        event.target.closest("button") ||
        event.target.closest("input"))
    ) {
      return;
    }
    event.preventDefault();
    void getCurrentWindow().startDragging();
  };

  const sortableItems = useMemo(() => tabs.map((tab) => `tab:${tab.id}`), [tabs]);

  // The whole strip (including its blank area) is a drop target so a pane dragged onto the
  // tab row detaches into a new appended tab. Indexed tab targets outrank this via dropPriority.
  const strip = useDroppable({ id: `tab-strip:${groupId}`, data: { type: "tab-strip", groupId, tabCount: tabs.length } });

  return (
    <div
      ref={strip.setNodeRef}
      data-testid="tab-strip"
      data-tab-group-id={groupId}
      data-dnd-type="tab-strip"
      onPointerDown={startWindowDrag}
      onContextMenu={handleTabStripContextMenu}
      className="relative flex h-tabbar shrink-0 items-stretch border-b border-border bg-card pr-1 select-none"
    >
      {leadingSpacer > 0 ? (
        <div
          data-testid="tab-strip-leading-spacer"
          style={{ width: `${leadingSpacer}px` }}
          className="shrink-0 border-r border-border"
        />
      ) : null}
      {leading ? <div className="no-drag flex min-w-0 max-w-[40%] shrink items-center pl-2 pr-1.5">{leading}</div> : null}
      <SortableContext items={sortableItems} strategy={horizontalListSortingStrategy}>
        <div ref={tablistRef} className="flex min-w-0 items-stretch overflow-x-auto scrollbar-none" role="tablist">
          {tabs.map((tab, index) => {
            const active = tab.id === activeTabId;
            const sleeping = isTerminalTab(tab) && sleepingSessionIds.has(tab.sessionId);
            const fileTitle = tab.kind === "file" && filePathsForTab ? filePathsForTab(tab).absolute : undefined;
            return (
              <SortableTab
                key={tab.id}
                tab={tab}
                groupId={groupId}
                index={index}
                active={active}
                unread={Boolean((unreadTabIds?.[tab.id] || activityByTabId?.[tab.id]?.hasUnread) && !active)}
                sleeping={sleeping}
                activity={activityByTabId?.[tab.id]}
                supervisorActing={Boolean(supervisorActingTabIds?.[tab.id])}
                connectionState={connectionStateByTabId?.[tab.id]}
                displayText={roleTabText(tab) ?? tabDisplayById?.[tab.id]?.text ?? fileTabLabelById[tab.id]}
                displayTooltip={tabDisplayById?.[tab.id]?.tooltip}
                fileTitle={fileTitle}
                isRenaming={renamingTabId === tab.id}
                renameValue={renameValue}
                onRenameValueChange={setRenameValue}
                onCommitRename={handleCommitRename}
                onCancelRename={handleCancelRename}
                onActivate={onActivate}
                onClose={onClose}
                onContextMenu={handleContextMenu}
                onOpenContextMenuAt={openTabContextMenuAt}
              />
            );
          })}
        </div>
        {showAdd ? (
          <div ref={addButtonRef} className="no-drag relative flex shrink-0 items-center">
            <IconButton
              label="New tab"
              title={newTerminalChord ? `New tab (${newTerminalChord})` : "New tab"}
              data-shortcut={offerBrowser ? "tab.newTerminal tab.newBrowser" : "tab.newTerminal"}
              aria-haspopup="menu"
              size="sm"
              className="no-drag my-auto ml-1"
              onClick={handleNewTabClick}
            >
              <Plus className="size-3.5" />
            </IconButton>
          </div>
        ) : null}
      </SortableContext>

      <div className="flex-1" />
      {actions ? <div className="no-drag ml-0.5 flex shrink-0 items-center gap-0.5">{actions}</div> : null}
    </div>
  );
}
