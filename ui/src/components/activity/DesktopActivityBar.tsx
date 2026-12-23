import { Activity, Bot, FolderGit2, Globe, Mail, Monitor, PanelLeft, PanelLeftClose, Settings2, type LucideIcon } from "lucide-react";
import { useEffect, useRef, type KeyboardEvent } from "react";

import { cn } from "../../lib/cn";
import { handleContextMenuKeyDown, openContextMenu, type NativeMenuEntry, type NativeMenuPoint } from "../../lib/contextMenu";
import { shortcutLabel, type ShortcutActionId } from "../../lib/shortcuts";
import { useShortcutOverrides, useShortcutPreset } from "../../lib/shortcutOverrides";
import type { ActivityMode } from "../../lib/sidebarPersistence";

/**
 * An attention badge on one rail mode: a count (supervisor decisions, agent-controlled tabs,
 * connected machines) or a bare dot when the mode only needs to say "something happened".
 */
export type ActivityBadge = number | "dot" | null | undefined;

export type DesktopActivityBarProps = {
  /** The selected mode. The rail never hides: it is the shell's top-level navigation. */
  mode: ActivityMode;
  onModeChange: (mode: ActivityMode) => void;
  /** What waits on the owner, as the Supervisor screen's "Needs you" counts it (`supervisorNeedsYouCount`). */
  supervisorBadge?: ActivityBadge;
  /** Lan worktrees whose agent finished or needs input. */
  worktreesBadge?: ActivityBadge;
  /** Browser tabs an agent controls or handed back. */
  browserBadge?: ActivityBadge;
  /** Remote Desktop sessions currently connected. */
  remoteDesktopBadge?: ActivityBadge;
  /** Unread inbox mail across every account. */
  mailBadge?: ActivityBadge;
  /** Drawer state, so the rail's toggle names the action it performs. */
  sidebarOpen?: boolean;
  onToggleSidebar?: () => void;
  onOpenResources?: () => void;
  onOpenSettings?: () => void;
  /** macOS draws its traffic lights inside the top-left titlebar band (72px wide x 36px tall).
   * The rail clears that 36px vertical band so mode buttons sit cleanly beneath the lights, while
   * the panel immediately to the right clears the remaining horizontal overhang (`MAC_TRAFFIC_LIGHT_OVERHANG`).
   */
  isMac?: boolean;
  /**
   * Test id of the Supervisor mode's badge. The shell keeps `collapsed-attention-badge` so the
   * attention count reads the same whether the drawer is open or collapsed.
   */
  supervisorBadgeTestId?: string;
  className?: string;
};

/** The rail order. Fixed, because the modes are physical positions a user learns. */
export const ACTIVITY_BAR_MODES: readonly ActivityMode[] = ["supervisor", "worktrees", "browser", "remoteDesktop", "mail"];

/** Horizontal span of the macOS window traffic lights from the window's left edge. */
export const MAC_TRAFFIC_LIGHT_WIDTH = 72;

/** Vertical clearance for the macOS Overlay titlebar strip (`h-titlebar` = 2.25rem = 36px). */
export const MAC_TRAFFIC_LIGHT_CLEARANCE = 36;

export const ACTIVITY_BAR_WIDTH = 48;

/** Horizontal traffic-light overhang past the 48px rail that the adjacent drawer/tab bar must clear. */
export const MAC_TRAFFIC_LIGHT_OVERHANG = Math.max(0, MAC_TRAFFIC_LIGHT_WIDTH - ACTIVITY_BAR_WIDTH);

type ModeMeta = { readonly label: string; readonly icon: LucideIcon; readonly shortcut: ShortcutActionId };

export const ACTIVITY_MODE_META: Record<ActivityMode, ModeMeta> = {
  supervisor: { label: "Supervisor", icon: Bot, shortcut: "activity.mode1" },
  worktrees: { label: "Worktrees", icon: FolderGit2, shortcut: "activity.mode2" },
  browser: { label: "Browser", icon: Globe, shortcut: "activity.mode3" },
  remoteDesktop: { label: "Remote Desktop", icon: Monitor, shortcut: "activity.mode4" },
  mail: { label: "Mail", icon: Mail, shortcut: "activity.mode5" },
};

function tooltipWithShortcut(label: string, shortcut: string, description?: string | null): string {
  const base = shortcut ? `${label} (${shortcut})` : label;
  return description ? `${base} - ${description}` : base;
}

/** The digits a count badge shows, or null when the badge is absent. */
function badgeText(badge: ActivityBadge): string | null {
  if (badge === "dot") return null;
  if (typeof badge !== "number" || !Number.isFinite(badge) || badge <= 0) return null;
  const count = Math.floor(badge);
  return count > 99 ? "99+" : String(count);
}

function hasDot(badge: ActivityBadge): boolean {
  return badge === "dot";
}

/** What a badge means, announced through `aria-describedby` so the mode name stays exact. */
function badgeDescription(badge: ActivityBadge): string | null {
  const count = badgeText(badge);
  if (count) return `${count} waiting`;
  return hasDot(badge) ? "Attention needed" : null;
}

function RailBadge({ badge, testId }: { readonly badge: ActivityBadge; readonly testId?: string }) {
  const count = badgeText(badge);
  if (count === null && !hasDot(badge)) return null;
  return (
    <span
      {...(testId ? { "data-testid": testId } : {})}
      aria-hidden="true"
      className={cn(
        "pointer-events-none absolute flex items-center justify-center rounded-full bg-status-warning font-semibold leading-none text-black",
        count === null ? "right-1 top-1 size-1.5" : "right-0.5 top-0.5 h-3.5 min-w-3.5 px-1 text-[9px]",
      )}
    >
      {count}
    </span>
  );
}

/**
 * The desktop shell's fixed left rail: five activity modes at the top, then Resources, Settings
 * and the drawer toggle at the bottom. It sits OUTSIDE `SidebarView` so the remote/mobile sidebar
 * keeps its own tree, and it stays visible when `Cmd+B` hides the drawer next to it.
 */
export function DesktopActivityBar({
  mode,
  onModeChange,
  supervisorBadge,
  worktreesBadge,
  browserBadge,
  remoteDesktopBadge,
  mailBadge,
  sidebarOpen = true,
  onToggleSidebar,
  onOpenResources,
  onOpenSettings,
  isMac = false,
  supervisorBadgeTestId,
  className,
}: DesktopActivityBarProps) {
  const tabRefs = useRef(new Map<ActivityMode, HTMLButtonElement>());
  const menuAbortRef = useRef<AbortController | null>(null);
  useEffect(() => () => menuAbortRef.current?.abort(), []);
  const { overrides } = useShortcutOverrides();
  const { preset } = useShortcutPreset();
  const settingsShortcut = shortcutLabel("settings.toggle", isMac, overrides, preset);
  const toggleSidebarShortcut = shortcutLabel("sidebar.left.toggle", isMac, overrides, preset);

  const badges: Record<ActivityMode, ActivityBadge> = {
    supervisor: supervisorBadge,
    worktrees: worktreesBadge,
    browser: browserBadge,
    remoteDesktop: remoteDesktopBadge,
    mail: mailBadge,
  };

  // Automatic activation: an arrow key both moves focus and selects, which is the WAI-ARIA
  // pattern for a tablist whose panels are always mounted.
  const handleKeyDown = (event: KeyboardEvent<HTMLElement>, index: number) => {
    let nextIndex: number | null = null;
    if (event.key === "ArrowDown" || event.key === "ArrowRight") nextIndex = (index + 1) % ACTIVITY_BAR_MODES.length;
    else if (event.key === "ArrowUp" || event.key === "ArrowLeft") {
      nextIndex = (index - 1 + ACTIVITY_BAR_MODES.length) % ACTIVITY_BAR_MODES.length;
    } else if (event.key === "Home") nextIndex = 0;
    else if (event.key === "End") nextIndex = ACTIVITY_BAR_MODES.length - 1;
    if (nextIndex === null) return;
    event.preventDefault();
    const next = ACTIVITY_BAR_MODES[nextIndex]!;
    onModeChange(next);
    tabRefs.current.get(next)?.focus();
  };

  const activate = (next: ActivityMode) => {
    // Always reported: the shell reopens a collapsed drawer when the already-active mode is
    // clicked, which is how the Supervisor badge reveals its panel.
    onModeChange(next);
  };

  const openModeMenu = (entry: ActivityMode, position: NativeMenuPoint) => {
    menuAbortRef.current?.abort();
    const controller = new AbortController();
    menuAbortRef.current = controller;
    const { label } = ACTIVITY_MODE_META[entry];
    const items: NativeMenuEntry[] = [
      ...(entry !== mode ? [{ kind: "item" as const, id: "switch", label: `Switch to ${label}` }] : []),
      ...(onToggleSidebar
        ? [{ kind: "item" as const, id: "toggle-sidebar", label: sidebarOpen ? "Collapse Sidebar" : "Show Sidebar", shortcut: toggleSidebarShortcut || undefined }]
        : []),
      { kind: "separator" },
      ...(onOpenResources ? [{ kind: "item" as const, id: "resources", label: "System Resources" }] : []),
      ...(onOpenSettings
        ? [{ kind: "item" as const, id: "settings", label: "Settings", shortcut: settingsShortcut || undefined, icon: "settings" }]
        : []),
    ];
    if (items.length === 0) return;
    void openContextMenu(
      "cmd_native_sidebar_context_menu",
      items,
      position,
      (id) => {
        if (id === "switch") activate(entry);
        else if (id === "toggle-sidebar") onToggleSidebar?.();
        else if (id === "resources") onOpenResources?.();
        else if (id === "settings") onOpenSettings?.();
      },
      { signal: controller.signal, ariaLabel: `${label} actions` },
    ).catch(() => undefined);
  };

  return (
    <aside
      data-testid="desktop-activity-bar"
      data-tauri-drag-region
      className={cn(
        "relative flex h-full shrink-0 flex-col items-center border-r border-border bg-card text-muted-foreground",
        className,
      )}
      style={{ width: `${ACTIVITY_BAR_WIDTH}px`, minWidth: `${ACTIVITY_BAR_WIDTH}px` }}
    >
      {isMac ? (
        // The traffic lights sit above the web view; the pad reserves their band and keeps the
        // window draggable instead of putting a mode button under the close button.
        <div
          data-testid="titlebar-traffic-light-pad"
          data-tauri-drag-region
          aria-hidden="true"
          className="w-full shrink-0"
          style={{ height: `${MAC_TRAFFIC_LIGHT_CLEARANCE}px` }}
        />
      ) : null}

      <div
        role="tablist"
        aria-label="Activity"
        aria-orientation="vertical"
        className="flex w-full flex-col items-center gap-1 px-1.5 py-1"
      >
        {ACTIVITY_BAR_MODES.map((entry, index) => {
          const { label, icon: Icon, shortcut } = ACTIVITY_MODE_META[entry];
          const selected = entry === mode;
          const badge = badges[entry];
          const description = badgeDescription(badge);
          const shortcutText = shortcutLabel(shortcut, isMac, overrides, preset);
          return (
            <button
              key={entry}
              ref={(element) => {
                if (element) tabRefs.current.set(entry, element);
                else tabRefs.current.delete(entry);
              }}
              type="button"
              role="tab"
              id={`activity-tab-${entry}`}
              data-testid={`activity-mode-${entry}`}
              data-mode={entry}
              data-shortcut={shortcut}
              aria-selected={selected}
              aria-label={label}
              aria-describedby={description ? `activity-badge-${entry}` : undefined}
              title={tooltipWithShortcut(label, shortcutText, description)}
              tabIndex={selected ? 0 : -1}
              onClick={() => activate(entry)}
              onContextMenu={(event) => {
                event.preventDefault();
                event.stopPropagation();
                openModeMenu(entry, { x: event.clientX, y: event.clientY });
              }}
              onKeyDown={(event) => {
                if (handleContextMenuKeyDown(event, (position) => openModeMenu(entry, position))) return;
                if (event.key === "Enter" || event.key === " ") {
                  event.preventDefault();
                  activate(entry);
                  return;
                }
                handleKeyDown(event, index);
              }}
              className={cn(
                "no-drag relative inline-flex size-9 items-center justify-center rounded-md transition-colors",
                "hover:bg-accent hover:text-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
                selected ? "bg-accent text-foreground" : "text-muted-foreground",
              )}
            >
              <Icon className="size-4" aria-hidden="true" />
              <RailBadge
                badge={badge}
                testId={entry === "supervisor" ? supervisorBadgeTestId ?? `activity-mode-${entry}-badge` : `activity-mode-${entry}-badge`}
              />
              {description ? (
                <span id={`activity-badge-${entry}`} className="sr-only">{description}</span>
              ) : null}
            </button>
          );
        })}
      </div>

      <div className="mt-auto flex w-full flex-col items-center gap-1 px-1.5 pb-2 pt-1">
        {onOpenResources ? (
          <button
            type="button"
            aria-label="System resources"
            title="System resources"
            data-testid="activity-resources"
            onClick={onOpenResources}
            className="no-drag inline-flex size-9 items-center justify-center rounded-md transition-colors hover:bg-accent hover:text-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
          >
            <Activity className="size-4" aria-hidden="true" />
          </button>
        ) : null}
        {onOpenSettings ? (
          <button
            type="button"
            data-shortcut="settings.toggle"
            aria-label="Settings"
            title={tooltipWithShortcut("Settings", settingsShortcut)}
            data-testid="activity-settings"
            onClick={onOpenSettings}
            className="no-drag inline-flex size-9 items-center justify-center rounded-md transition-colors hover:bg-accent hover:text-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
          >
            <Settings2 className="size-4" aria-hidden="true" />
          </button>
        ) : null}
        {onToggleSidebar ? (
          <button
            type="button"
            data-shortcut="sidebar.left.toggle"
            aria-label={sidebarOpen ? "Collapse sidebar" : "Show sidebar"}
            title={tooltipWithShortcut(sidebarOpen ? "Collapse sidebar" : "Show sidebar", toggleSidebarShortcut)}
            aria-expanded={sidebarOpen}
            data-testid="activity-drawer-toggle"
            onClick={onToggleSidebar}
            className="no-drag inline-flex size-9 items-center justify-center rounded-md transition-colors hover:bg-accent hover:text-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
          >
            {sidebarOpen ? <PanelLeftClose className="size-4" aria-hidden="true" /> : <PanelLeft className="size-4" aria-hidden="true" />}
          </button>
        ) : null}
      </div>
    </aside>
  );
}
