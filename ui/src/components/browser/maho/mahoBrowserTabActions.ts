// Shared tab transitions for the Maho browser sidebar.
//
// Favorites, Pinned, Folders and Today all edit the same `browserStore`, so every
// move lives here exactly once: a click handler and a drag-and-drop hand-off call
// the same function, and the only place that knows how a full Favorites grid
// reports itself is `addTabToFavorites`. Components stay presentational.

import { toast } from "sonner";
import { browserErrorText } from "../../../lib/browserErrorText";
import { tr } from "../../../mail/app/i18n/language";
import { closeBrowser } from "../../../lib/browserTauri";
import { browserTabNavigation } from "../../../lib/browserTabNavigation";
import { sharedClosedTabStack, type ClosedBrowserTab } from "../../../lib/closedTabStack";
import { isForeignLocalhostTab } from "../../../lib/syncedTabBehavior";
import { closeBrowserSessionFromSplit } from "../../../lib/worktreeBrowserBridge";
import {
  browserSessionPendingOnShow,
  ensureBrowserSessionOnShow,
  suspendBrowserSession,
} from "../../../state/browserSessionHydration";
import { reportMahoActionFailure } from "./browserModeShortcutEvent";

import {
  selectFavoriteTabs,
  selectSplitSecondaryId,
  selectTabsInSection,
  type BrowserSection,
  type BrowserStore,
  type BrowserStoreTab,
  type BrowserWorktreeTag,
} from "../../../state/browserStore";

/** Unloads a tab; the close is shared with restores so they run in order. */
export function suspendMahoTab(store: BrowserStore, browserId: string): Promise<void> {
  return suspendBrowserSession(browserId, store);
}

/**
 * Records a Maho tab the user is closing on the shared closed-tab stack, so "reopen closed tab"
 * brings it back from Browser mode or worktrees and after a restart. The stack never writes a
 * private tab to disk; transient mini sessions are not tabs the user kept, so they are skipped.
 * Returns the recorded entry, or null when nothing was recorded.
 */
export function rememberClosedMahoTab(store: BrowserStore, browserId: string): ClosedBrowserTab | null {
  const entry = closedMahoTabEntry(store, browserId);
  if (entry) sharedClosedTabStack().push(entry);
  return entry;
}

function closedMahoTabEntry(store: BrowserStore, browserId: string): ClosedBrowserTab | null {
  const tab = store.getState().tabs[browserId];
  if (!tab || !tab.url || browserId === store.getState().miniBrowserId) return null;
  return {
    kind: "browser",
    url: tab.url,
    profileId: tab.private ? "private" : tab.profileId,
    worktreePath: tab.worktreeTag?.worktreePath,
  };
}

/**
 * A close the host refused left the session running behind no row. The row comes back (out of
 * the archive `closeTab` put it in; not into a split, whose pane the host already dropped), and
 * if it was the Space's page and nothing replaced it, it is again, so Mod+W can close it again.
 * A row that reappeared meanwhile is kept.
 */
function restoreUnclosedMahoTab(store: BrowserStore, tab: BrowserStoreTab, wasActive: boolean): void {
  store.setState((prev) => {
    if (prev.tabs[tab.browserId]) return prev;
    const reactivate = wasActive && !prev.activeBrowserIdBySpace[tab.spaceId];
    return {
      ...prev,
      tabs: { ...prev.tabs, [tab.browserId]: tab },
      archive: prev.archive.filter((entry) => entry.tab.browserId !== tab.browserId),
      ...(reactivate ? {
        activeBrowserIdBySpace: { ...prev.activeBrowserIdBySpace, [tab.spaceId]: tab.browserId },
        mru: [tab.browserId, ...prev.mru.filter((id) => id !== tab.browserId)],
      } : {}),
    };
  });
}

/**
 * The person closes a Maho tab (its row's x, Mod+W): it is recorded for "reopen closed tab",
 * leaves the store and any worktree split, and its session ends. `onSessionClosed` tells the host
 * so no worktree layout keeps (and persists) a pane for it. Returns the session close, or null
 * when the store had no such tab. The record cannot be reopened until the close settles, so a
 * reopen meanwhile cannot duplicate the tab. A rejected close restores the row (its session was
 * never destroyed, so it keeps its back/forward stack) and withdraws the record.
 */
export function closeMahoTab(
  store: BrowserStore,
  browserId: string,
  onSessionClosed?: (browserId: string) => void,
): Promise<void> | null {
  const before = store.getState();
  const tab = before.tabs[browserId];
  const wasActive = Boolean(tab && before.activeBrowserIdBySpace[tab.spaceId] === browserId);
  const entry = closedMahoTabEntry(store, browserId);
  let closing: Promise<void> | null = null;
  closeBrowserSessionFromSplit(browserId, (id) => {
    onSessionClosed?.(id);
    const task = closeBrowser(id).then(() => {
      browserTabNavigation.forget(id);
    }, (error: unknown) => {
      if (tab) restoreUnclosedMahoTab(store, tab, wasActive);
      if (entry) sharedClosedTabStack().remove(entry);
      throw error;
    });
    if (entry) sharedClosedTabStack().push(entry, task);
    closing = task;
  }, store);
  return closing;
}

/** Closes a Maho tab from its row exactly as Mod+W does. */
export function closeMahoTabFromRow(
  store: BrowserStore,
  browserId: string,
  onSessionClosed?: (browserId: string) => void,
): void {
  void closeMahoTab(store, browserId, onSessionClosed)?.catch(reportMahoActionFailure("Close tab"));
}

/**
 * Whether a row has no live native session behind it: the person unloaded it, or its session
 * failed to restore or lost its engine (`hydrationError`). Activating such a row recreates it.
 */
export function tabNeedsSession(tab: BrowserStoreTab): boolean {
  return Boolean(tab.suspended || tab.hydrationError);
}

/** What an errored row or tile tells the person (tooltip and accessible description), or null. */
export function tabErrorText(tab: BrowserStoreTab): string | null {
  return tab.hydrationError
    ? `${browserErrorText(tab.hydrationError)} ${tr("Open the tab to retry.", "다시 시도하려면 탭을 여세요.")}`
    : null;
}

export async function activateMahoTab(store: BrowserStore, browserId: string, onActivate?: (id: string) => void): Promise<void> {
  // Waits for a pending Unload, then brings the session back on the same browserId when the row has
  // none: unloaded, restored at launch, or failed (an errored session is adopted if it still lives).
  // Foreign localhost tabs NEVER open a local session — they select the row so the canvas opens
  // Live View (if origin is online) or renders "Only on <machine>" (if offline).
  const beforeState = store.getState();
  const before = beforeState.tabs[browserId];
  let restored = false;
  if (!isForeignLocalhostTab(before, beforeState.localMachineId)) {
    if (browserSessionPendingOnShow(browserId, store) || (before && tabNeedsSession(before))) {
      await ensureBrowserSessionOnShow(browserId, store);
      restored = true;
    }
  }
  const tab = store.getState().tabs[browserId];
  if (!tab) return;
  if (restored) {
    browserTabNavigation.restore(browserId, tab.url, Boolean(tab.canGoBack || tab.canGoForward));
  }
  if (onActivate) onActivate(browserId);
  else landOnMahoTab(store, browserId);
}

/** Shows a tab in its Space: a tab already on screen as the second split pane is focused there. */
export function landOnMahoTab(store: BrowserStore, browserId: string): void {
  const state = store.getState();
  const tab = state.tabs[browserId];
  if (!tab) return;
  if (browserId === selectSplitSecondaryId(state, tab.spaceId)) store.focusSplitPane(browserId);
  else store.touch(browserId);
  store.setActiveSpace(tab.spaceId);
}

/** Maho's 4x3 grid holds twelve favorites; the thirteenth add is refused with this toast. */
export const FAVORITE_LIMIT_MESSAGE = "Favorites are full (12 max). Unpin a tile to make room.";

/** Moves a tab into the shared Favorites grid, toasting when the grid is full. */
export function addTabToFavorites(store: BrowserStore, browserId: string): boolean {
  const result = store.moveTab(browserId, { section: "favorite", folderId: null });
  if (result.ok) return true;
  if (result.error === "favorite-limit") {
    toast.error(tr(FAVORITE_LIMIT_MESSAGE, "즐겨찾기가 가득 찼습니다(최대 12개). 자리를 만들려면 타일 고정을 해제하세요."));
  }
  return false;
}

/** Pins a tab, optionally straight into a folder. */
export function moveTabToPinned(store: BrowserStore, browserId: string, folderId: string | null = null): boolean {
  return store.moveTab(browserId, { section: "pinned", folderId }).ok;
}

/** Sends a pinned/favorite tab back to Today. */
export function moveTabToToday(store: BrowserStore, browserId: string): boolean {
  return store.moveTab(browserId, { section: "today", folderId: null }).ok;
}

/**
 * Clears Today for one Space and offers an Undo that restores exactly the tabs this
 * call archived (archive entries are prepended, so the newest `count` are ours).
 */
export function clearTodayWithUndo(store: BrowserStore, spaceId: string): number {
  const count = store.clearToday(spaceId);
  if (count === 0) return 0;
  const cleared = store.getState().archive.slice(0, count).map((entry) => entry.tab.browserId);
  toast.success(`Cleared ${count} ${count === 1 ? "tab" : "tabs"} from Today`, {
    action: {
      label: "Undo",
      onClick: () => {
        store.restoreFromArchiveBatch(cleared);
      },
    },
  });
  return count;
}

/** A tab's bare host, Maho-style, never the full URL. */
export function displayHost(url: string): string {
  if (!url || url === "about:blank") return "New Tab";
  try {
    const parsed = new URL(url);
    if (parsed.protocol === "file:") {
      const name = parsed.pathname.split("/").filter(Boolean).pop();
      return name ? decodeURIComponent(name) : "File";
    }
    const host = parsed.hostname.replace(/^www\./, "");
    return host || parsed.protocol.replace(/:$/, "");
  } catch {
    return url;
  }
}

/** Host plus path, for the tile tooltip and the pill's title attribute. */
export function displayUrl(url: string): string {
  if (!url || url === "about:blank") return "about:blank";
  try {
    const parsed = new URL(url);
    const path = parsed.pathname === "/" ? "" : parsed.pathname.replace(/\/$/, "");
    return `${parsed.host}${path}${parsed.search}`;
  } catch {
    return url;
  }
}

/** Short badge text for a tab attached to a worktree. */
export function worktreeTagLabel(tag: BrowserWorktreeTag): string {
  if (tag.label) return tag.label;
  const parts = tag.worktreePath.split(/[\\/]/).filter(Boolean);
  return parts.pop() ?? tag.worktreePath;
}

/** What a draggable/droppable carries through dnd-kit. */
export type MahoDropTarget =
  | { kind: "tab"; tabId: string }
  | { kind: "section"; section: BrowserSection; folderId?: string | null };

const TAB_DRAG_PREFIX = "maho-tab:";
const SECTION_DRAG_PREFIX = "maho-section:";
const FOLDER_DRAG_PREFIX = "maho-folder:";

/** A stable dnd-kit id for a tab, a section body, or a folder row. */
export function mahoDragId(target: MahoDropTarget): string {
  if (target.kind === "tab") return `${TAB_DRAG_PREFIX}${target.tabId}`;
  if (target.folderId) return `${FOLDER_DRAG_PREFIX}${target.folderId}`;
  return `${SECTION_DRAG_PREFIX}${target.section}`;
}

/** Inverse of `mahoDragId`; an unknown id is ignored instead of moving a tab at random. */
export function parseMahoDragId(id: string): MahoDropTarget | null {
  if (id.startsWith(TAB_DRAG_PREFIX)) return { kind: "tab", tabId: id.slice(TAB_DRAG_PREFIX.length) };
  if (id.startsWith(FOLDER_DRAG_PREFIX)) {
    return { kind: "section", section: "pinned", folderId: id.slice(FOLDER_DRAG_PREFIX.length) };
  }
  if (id.startsWith(SECTION_DRAG_PREFIX)) {
    const section = id.slice(SECTION_DRAG_PREFIX.length);
    if (section === "favorite" || section === "pinned" || section === "today") {
      return { kind: "section", section };
    }
  }
  return null;
}

/**
 * Resolves one drop: a drag onto a section body moves the tab to that section (or
 * folder); a drag onto another tab seats the dragged tab at that tab's slot, which
 * is exactly `arrayMove` semantics because `moveTab` removes the tab before seating.
 */
export function applyMahoDrop(store: BrowserStore, active: MahoDropTarget, over: MahoDropTarget): boolean {
  if (active.kind !== "tab") return false;
  const state = store.getState();
  if (!state.tabs[active.tabId]) return false;

  if (over.kind === "section") {
    if (over.section === "favorite") return addTabToFavorites(store, active.tabId);
    const folderId = over.section === "pinned" ? over.folderId ?? null : null;
    return store.moveTab(active.tabId, { section: over.section, folderId }).ok;
  }

  if (over.tabId === active.tabId) return false;
  const overTab = state.tabs[over.tabId];
  if (!overTab) return false;
  const group = overTab.section === "favorite"
    ? selectFavoriteTabs(state)
    : selectTabsInSection(
      state,
      overTab.spaceId,
      overTab.section,
      overTab.section === "pinned" ? overTab.folderId : undefined,
    );
  const index = group.findIndex((tab) => tab.browserId === over.tabId);
  if (index < 0) return false;

  const result = store.moveTab(active.tabId, {
    section: overTab.section,
    folderId: overTab.section === "pinned" ? overTab.folderId ?? null : null,
    index,
  });
  if (result.ok) return true;
  if (result.error === "favorite-limit") {
    toast.error(tr(FAVORITE_LIMIT_MESSAGE, "즐겨찾기가 가득 찼습니다(최대 12개). 자리를 만들려면 타일 고정을 해제하세요."));
  }
  return false;
}
