import { useCallback, useRef, useSyncExternalStore } from "react";

import {
  createRegistryUuid,
  formatRegistryErrorReason,
  isDaemonUpgradeRequiredError,
  isSafeFaviconUrl,
  isSyncableSharedTabUrl,
  isValidRank,
  rankAfter,
  rankBetweenOpt,
  rankInitial,
  type BrowserRegistryApplyResult,
  type BrowserRegistryOp,
  type BrowserRegistrySnapshot,
  type TabInstance,
} from "../lib/browserRegistryModel";
import { isPrivateBrowserProfileId } from "../lib/browserSettings";
import { BROWSER_STORE_MIGRATION_KEY, BROWSER_STORE_STORAGE_KEY } from "../lib/storageKeys";
import {
  isTabProtectedFromRemoteClose,
  resolveRemoteNavigationForLiveTab,
  sanitizePageState,
  type PendingRemoteNavigation,
  type TabProtectionSignals,
} from "../lib/syncedTabBehavior";
import type { BrowserEngine } from "../lib/types";

/**
 * Global browser store: one place owns every browser tab, independent of any worktree layout.
 * A worktree split pane holds a `browserId` reference (`splitAttachments`) instead of owning the
 * session, so deleting a worktree never closes the user's tabs and the very same session can be
 * drawn fullscreen in Browser mode or inside a split without a reload.
 *
 * Persistence is `ferryx.browser.store:v1`; private tabs are never written to disk. A malformed
 * blob restores an empty default store with a console warning - this module never throws at the
 * boundary of untrusted storage.
 */

export const DEFAULT_SPACE_ID = "space-default";
export const DEFAULT_SPACE_NAME = "Personal";
export const DEFAULT_SPACE_COLOR = "#6C8CFF";
export const DEFAULT_PROFILE_ID = "default";
export const DEFAULT_PROFILE_NAME = "Default";
/** Favorites are one shared 4x3 grid: 12 tiles across every Space. */
export const MAX_FAVORITES = 12;
/** Most-recently-used switcher depth. */
export const MAX_MRU_ENTRIES = 100;
/** How many dismissed Now Playing sessions are remembered. */
export const MAX_DISMISSED_MEDIA_SESSIONS = 50;

export type BrowserSection = "favorite" | "pinned" | "today";

export type BrowserWorktreeTag = {
  workspaceId: string;
  worktreePath: string;
  label?: string;
};

export const SPACE_IDENTITY_ICONS = ["Briefcase", "House", "Code", "BookOpen", "Palette", "Globe", "Rocket", "Heart", "Star", "Music", "Coffee", "GraduationCap"] as const;
export type SpaceIdentityIcon = typeof SPACE_IDENTITY_ICONS[number];
export function isSpaceIdentityIcon(value: unknown): value is SpaceIdentityIcon {
  return typeof value === "string" && (SPACE_IDENTITY_ICONS as readonly string[]).includes(value);
}

export type BrowserTabPageState = {
  scrollX: number;
  scrollY: number;
  zoom: number;
  forUrl: string;
};

export type BrowserTabRemoteNavigation = PendingRemoteNavigation;

export type BrowserTabRemotelyClosed = {
  machineName: string;
  machineId?: string;
  closedAt: number;
};

export type BrowserSharedProfile = {
  id: string;
  name: string;
  color?: string;
  icon?: string;
  order: number;
  rank?: string;
};

export type BrowserAgentTab = {
  tabId: string;
  browserId: string;
  owner: "desktop" | "headless";
  state: "asleep" | "live";
  profileId?: string;
  url?: string;
  title?: string;
  updatedAt: number;
};

export type BrowserRegistryRefusal = {
  code: string;
  message: string;
  at: number;
};

export type BrowserRegistryMode = "local" | "registry";

export type BrowserRegistryBridge = {
  apply: (ops: BrowserRegistryOp[], baseRevision?: number) => Promise<BrowserRegistryApplyResult>;
  get?: (since?: number) => Promise<BrowserRegistrySnapshot>;
  localDeviceId?: string;
  getDeviceNames?: () => Readonly<Record<string, string>>;
  onRefusal?: (refusal: BrowserRegistryRefusal) => void;
  /** Optional runtime hook reporting live protection signals (media/unsaved input/visibility/agent). */
  getTabProtectionSignals?: (tab: BrowserStoreTab) => Partial<TabProtectionSignals>;
  /** Fires when a remote close removes an unprotected tab (triggers Undo toast & closes hidden webview). */
  onRemoteTabClosed?: (entry: BrowserArchiveEntry, liveBrowserId?: string) => void;
};

export type BrowserSpace = {
  id: string;
  name: string;
  /** Hex color driving the Space palette. */
  color: string;
  icon?: string;
  profileId?: string;
  order: number;
  rank?: string;
};

export type BrowserStoreTab = {
  /** Key in `state.tabs`: equals `tabId` in registry mode, or local session id in legacy mode. */
  browserId: string;
  /** Shared registry tab identifier (`browserRegistryV1`). Matches `browserId` when registry-backed. */
  tabId?: string;
  /** Local runtime browser session id from daemon `instances` when `state === "live"`. */
  liveBrowserId?: string;
  /** Local runtime lifecycle state on this machine (`"asleep"` until materialized as a webview). */
  state?: "asleep" | "live";
  /** Which local runtime owns the live instance (`"desktop"` or `"headless"`). */
  instanceOwner?: "desktop" | "headless";
  spaceId: string;
  url: string;
  title: string;
  faviconUrl?: string;
  suspended?: boolean;
  profileId?: string;
  section: BrowserSection;
  /** Only pinned tabs live inside folders. */
  folderId?: string;
  /** Position inside its own section/folder; renumbered by `moveTab`. */
  order: number;
  /** Fractional base-62 CRDT rank mirrored from the daemon registry. */
  rank?: string;
  /** Machine id where this tab was opened (gates first-sync deduplication). */
  originMachineId?: string;
  originWorkspaceKey?: string;
  /** Optional scroll/zoom page state synced on the tab record. */
  pageState?: BrowserTabPageState;
  lastActiveAt: number;
  worktreeTag?: BrowserWorktreeTag;
  /** An agent is acting on the tab now (the backend's live lease or a live controller's grant);
   * mirrored from the agent overview and never persisted, so a restart cannot resurrect it. */
  agentControlled?: boolean;
  private?: boolean;
  engine?: BrowserEngine;
  /** Live host state mirrored from `browser_state_changed`; never persisted. */
  loading?: boolean;
  canGoBack?: boolean;
  canGoForward?: boolean;
  /** Structured IPC code of a failed startup hydration; the tab offers reload instead. */
  hydrationError?: string;
  /** Non-blocking incoming navigation from another machine for a live tab; never persisted. */
  pendingRemoteNavigation?: BrowserTabRemoteNavigation;
  /** Dismissed remote navigation URL ignored until a newer URL arrives; never persisted. */
  dismissedRemoteNavigationUrl?: string;
  /** Live protected tab closed on another machine; stays open until left or kept; never persisted. */
  remotelyClosed?: BrowserTabRemotelyClosed;
  /** Live media playback flag mirrored from media events; never persisted. */
  playingMedia?: boolean;
  /** Live unsaved form input flag protecting the tab from remote eviction; never persisted. */
  hasUnsavedInput?: boolean;
};

export type BrowserFolder = {
  id: string;
  spaceId: string;
  name: string;
  parentId?: string;
  order: number;
  rank?: string;
};

/**
 * Why a tab left for the archive: the person closed it, Clear Today swept it, the host ended
 * its session without the person asking, or another synced device closed it (`"remote-closed"`).
 */
export type BrowserArchiveReason = "closed" | "cleared" | "host-closed" | "remote-closed";

export type BrowserArchiveEntry = {
  tab: BrowserStoreTab;
  archivedAt: number;
  reason: BrowserArchiveReason;
  /** Display name or id of the machine that closed this tab (`"Closed on <machine>"`). */
  closedOnMachine?: string;
};

export type BrowserSplitAttachment = {
  workspaceId: string;
  tabId: string;
  leafId: string;
};

export type BrowserStoreState = {
  spaces: Readonly<Record<string, BrowserSpace>>;
  folders: Readonly<Record<string, BrowserFolder>>;
  tabs: Readonly<Record<string, BrowserStoreTab>>;
  archive: readonly BrowserArchiveEntry[];
  /** browserIds (tabIds in registry mode), most recently used first. */
  mru: readonly string[];
  activeSpaceId: string;
  activeBrowserIdBySpace: Readonly<Record<string, string | null>>;
  splitSecondaryBySpace?: Readonly<Record<string, string | null>>;
  focusedBrowserIdBySpace?: Readonly<Record<string, string | null>>;
  miniBrowserId: string | null;
  /** browserId -> the split pane currently showing it. */
  splitAttachments: Readonly<Record<string, BrowserSplitAttachment>>;
  /**
   * Now Playing sessions the user dismissed, keyed by the page's media session id. Keyed by
   * session rather than by tab so a new track in the same tab shows the card again.
   */
  dismissedMediaSessionIds: readonly string[];
  /** Shared browser profiles hydrated from the daemon registry (never includes `private`). */
  profiles?: Readonly<Record<string, BrowserSharedProfile>>;
  /** Device-local `profileId -> dirId` map hydrated from the daemon registry. */
  profileDirs?: Readonly<Record<string, string>>;
  /** Device-local agent-opened tabs in this machine's `"Agents"` group (never synced). */
  agentTabs?: readonly BrowserAgentTab[];
  /** `"registry"` when backed by a `browserRegistryV1` daemon; `"local"` on older daemons. */
  registryMode?: BrowserRegistryMode;
  /** Latest committed daemon registry revision reflected in this store. */
  registryRevision?: number;
  /** Most recent daemon refusal surfaced after an optimistic rollback. */
  lastRegistryError?: BrowserRegistryRefusal | null;
  /** Device-local machine id from the attached registry bridge; never synced. */
  localMachineId?: string;
  /** Device-local map of known `deviceId -> displayName`; never synced. */
  deviceNames?: Readonly<Record<string, string>>;
};

export type BrowserStoreErrorCode =
  | "favorite-limit"
  | "unknown-tab"
  | "unknown-space"
  | "unknown-folder"
  | "unknown-profile"
  | "unknown-archive-entry"
  | "cannot-delete-last-space"
  | "protected-record"
  | "invalid-name";

export type BrowserStoreFailure = { ok: false; error: BrowserStoreErrorCode };
export type BrowserStoreSuccess<T> = { ok: true; value: T };
export type BrowserStoreResult<T> = BrowserStoreSuccess<T> | BrowserStoreFailure;

export type CreateSpaceInput = { name: string; color?: string; icon?: string; profileId?: string };

export type UpsertBrowserTabInput = {
  browserId: string;
  spaceId?: string;
  url?: string;
  title?: string | null;
  faviconUrl?: string | null;
  section?: BrowserSection;
  folderId?: string | null;
  order?: number;
  lastActiveAt?: number;
  worktreeTag?: BrowserWorktreeTag | null;
  agentControlled?: boolean;
  private?: boolean;
  engine?: BrowserEngine;
  suspended?: boolean;
  profileId?: string;
};

export type MoveTabTarget = {
  spaceId?: string;
  section?: BrowserSection;
  folderId?: string | null;
  index?: number;
};

export type CreateFolderInput = { name: string; spaceId?: string; parentId?: string | null };

export type CreateProfileInput = {
  name: string;
  color?: string;
  icon?: string;
  id?: string;
  dirId?: string;
};

export type BrowserStoreActions = {
  createSpace: (input: CreateSpaceInput) => BrowserStoreResult<BrowserSpace>;
  renameSpace: (spaceId: string, name: string) => BrowserStoreResult<BrowserSpace>;
  recolorSpace: (spaceId: string, color: string) => BrowserStoreResult<BrowserSpace>;
  /** Removes the Space and reassigns its tabs and folders to the next Space. */
  deleteSpace: (spaceId: string) => BrowserStoreResult<BrowserSpace>;
  reorderSpaces: (spaceId: string, toIndex: number) => BrowserStoreResult<readonly BrowserSpace[]>;
  setActiveSpace: (spaceId: string) => BrowserStoreResult<BrowserSpace>;

  setSpaceIcon: (spaceId: string, icon?: string) => BrowserStoreResult<BrowserSpace>;
  setSuspended: (browserId: string, suspended: boolean) => BrowserStoreResult<BrowserStoreTab>;
  upsertTab: (input: UpsertBrowserTabInput) => BrowserStoreResult<BrowserStoreTab>;
  /**
   * Closes a tab; non-private tabs are archived under `reason` (default `"closed"`) and can be
   * restored. A host-closed Mini Pane tab is not archived: it was never a tab the person kept.
   */
  closeTab: (
    browserId: string,
    options?: { reason?: Exclude<BrowserArchiveReason, "cleared" | "remote-closed"> },
  ) => BrowserStoreResult<{ tab: BrowserStoreTab; archived: boolean }>;
  /** Closes and archives multiple tabs in a single state commit and registry transaction. */
  closeTabsBatch: (
    browserIds: readonly string[],
    options?: { reason?: Exclude<BrowserArchiveReason, "cleared" | "remote-closed"> },
  ) => { closedIds: string[]; archivedCount: number };
  moveTab: (browserId: string, target: MoveTabTarget) => BrowserStoreResult<BrowserStoreTab>;
  /** Creates/reuses pinned folders and moves grouped tabs in a single state commit and registry transaction. */
  tidyTabsBatch: (
    spaceId: string,
    groups: ReadonlyArray<{ domain: string; browserIds: readonly string[] }>,
  ) => { foldersCreated: BrowserFolder[]; moved: Array<{ browserId: string; folderId: string }> };

  createFolder: (input: CreateFolderInput) => BrowserStoreResult<BrowserFolder>;
  renameFolder: (folderId: string, name: string) => BrowserStoreResult<BrowserFolder>;
  /** Deletes the folder, reparenting its child folders and moving its tabs to the parent. */
  deleteFolder: (folderId: string) => BrowserStoreResult<BrowserFolder>;

  createProfile: (input: CreateProfileInput) => BrowserStoreResult<BrowserSharedProfile>;
  renameProfile: (profileId: string, name: string) => BrowserStoreResult<BrowserSharedProfile>;
  deleteProfile: (profileId: string) => BrowserStoreResult<BrowserSharedProfile>;

  /** Archives every Today tab of the Space. Returns how many tabs were archived. */
  clearToday: (spaceId?: string) => number;
  restoreFromArchive: (browserId: string) => BrowserStoreResult<BrowserStoreTab>;
  /** Restores multiple archived tabs in a single state commit and registry transaction. */
  restoreFromArchiveBatch: (browserIds: readonly string[]) => BrowserStoreTab[];

  touch: (browserId: string) => BrowserStoreResult<BrowserStoreTab>;
  openSplit: (spaceId?: string, browserId?: string) => string | null;
  closeSplit: (spaceId?: string) => void;
  swapSplit: (spaceId?: string) => boolean;
  focusSplitPane: (browserId: string) => BrowserStoreResult<BrowserStoreTab>;
  setMini: (browserId: string | null) => BrowserStoreResult<string | null>;
  promoteMini: (spaceId?: string) => BrowserStoreResult<BrowserStoreTab>;

  attachSplit: (browserId: string, attachment: BrowserSplitAttachment) => BrowserStoreResult<BrowserSplitAttachment>;
  detachSplit: (browserId: string) => boolean;
  /** Worktree deletion: only the split references go, the tabs stay. */
  detachAllForWorkspace: (workspaceId: string) => number;

  /** Hides the Now Playing card for one media session; a new session shows it again. */
  dismissMediaSession: (sessionId: string) => void;

  /** Updates `pageState` (`{scrollX, scrollY, zoom, forUrl}`) on a tab and writes `updateTabPageState` in registry mode. */
  updateTabPageState: (browserId: string, pageState: BrowserTabPageState | null) => BrowserStoreResult<BrowserStoreTab>;
  /** Updates live protection flags (`playingMedia`, `hasUnsavedInput`) and reaps unprotected remotely closed tabs. */
  setTabRuntimeFlags: (
    browserId: string,
    flags: { playingMedia?: boolean; hasUnsavedInput?: boolean },
  ) => BrowserStoreResult<BrowserStoreTab>;
  /** Accepts a live tab's pending remote navigation (user clicked "Go"), returning the new URL. */
  acceptRemoteNavigation: (browserId: string) => BrowserStoreResult<{ tab: BrowserStoreTab; url: string }>;
  /** Dismisses a live tab's pending remote navigation until a newer different URL arrives. */
  dismissRemoteNavigation: (browserId: string) => BrowserStoreResult<BrowserStoreTab>;
  /**
   * Undoes a remote close (from the Undo toast/archive or a protected `"Closed on <machine>"` tab)
   * by opening a brand-new `tabId` with the same URL, space, profile, section, folder, and rank.
   */
  undoRemoteClose: (oldTabId: string) => BrowserStoreResult<BrowserStoreTab>;
  /** Closes and archives a protected `remotelyClosed` tab immediately when the user clicks "Close now". */
  dismissRemotelyClosedTab: (browserId: string) => BrowserStoreResult<{ tab: BrowserStoreTab; archived: boolean }>;
  /** Re-evaluates all `remotelyClosed` tabs and archives any whose protection has ended. */
  reapRemotelyClosedTabs: () => readonly BrowserArchiveEntry[];
  /** Promotes a device-local agent tab from `"Agents"` into a real shared tab in `spaceId`. */
  keepAgentTab: (tabId: string, spaceId?: string) => BrowserStoreResult<BrowserStoreTab>;
};

export type HydrateFromRegistrySnapshotOptions = {
  localDeviceId?: string;
  deviceNames?: Readonly<Record<string, string>>;
  getProtectionSignals?: (tab: BrowserStoreTab) => Partial<TabProtectionSignals>;
  onRemoteTabClosed?: (entry: BrowserArchiveEntry, liveBrowserId?: string) => void;
};

export type BrowserStore = BrowserStoreActions & {
  getState: () => BrowserStoreState;
  subscribe: (listener: (state: BrowserStoreState) => void) => () => void;
  setState: (updater: (prev: BrowserStoreState) => BrowserStoreState) => void;
  reset: () => void;
  /** Attaches a daemon registry bridge (`browserRegistryV1`). Returns a detacher. */
  attachRegistry: (bridge: BrowserRegistryBridge) => () => void;
  /** Projects a daemon `BrowserRegistrySnapshot` into the store while keeping device-only state and private tabs. */
  hydrateFromRegistrySnapshot: (
    snapshot: BrowserRegistrySnapshot,
    options?: HydrateFromRegistrySnapshotOptions,
  ) => void;
  /** Remaps device-only ids (active space, selection, MRU, splits, mini) after one-time UUID import. */
  remapLocalIds: (maps: {
    spaceIdMap?: Readonly<Record<string, string>>;
    tabIdMap?: Readonly<Record<string, string>>;
  }) => void;
  /** Waits for all queued optimistic registry ops to settle (deterministic test seam). */
  flushRegistryOps: () => Promise<void>;
  /** Clears `lastRegistryError`. */
  clearRegistryError: () => void;
  /** Synchronously flushes any pending coalesced localStorage write. */
  flushPersist: () => void;
};

export type BrowserStoreOptions = {
  storage?: Storage | null;
  now?: () => number;
  createId?: (prefix: string) => string;
  initialState?: BrowserStoreState;
  /** Coalesce localStorage writes over this window (ms). Defaults to 150ms for default localStorage and 0 for injected test Storage. */
  persistDebounceMs?: number;
};

const SECTION_VALUES: readonly BrowserSection[] = ["favorite", "pinned", "today"];
const ARCHIVE_REASON_VALUES: readonly BrowserArchiveReason[] = ["closed", "cleared", "host-closed", "remote-closed"];

type PersistedLocalTabMeta = {
  lastActiveAt?: number;
  worktreeTag?: BrowserWorktreeTag;
};

type ParsedBrowserStateResult = {
  state: BrowserStoreState;
  localTabMeta?: Record<string, PersistedLocalTabMeta>;
};

function failure(error: BrowserStoreErrorCode): BrowserStoreFailure {
  return { ok: false, error };
}

function success<T>(value: T): BrowserStoreSuccess<T> {
  return { ok: true, value };
}

function defaultStorage(): Storage | null {
  if (typeof window === "undefined") return null;
  try {
    return window.localStorage;
  } catch {
    return null;
  }
}

function readString(value: unknown): string | undefined {
  return typeof value === "string" && value.trim().length > 0 ? value : undefined;
}

function readFiniteNumber(value: unknown): number | undefined {
  return typeof value === "number" && Number.isFinite(value) ? value : undefined;
}

function asRecord(value: unknown): Record<string, unknown> | null {
  return value !== null && typeof value === "object" && !Array.isArray(value)
    ? (value as Record<string, unknown>)
    : null;
}

function isSection(value: unknown): value is BrowserSection {
  return typeof value === "string" && (SECTION_VALUES as readonly string[]).includes(value);
}

function isArchiveReason(value: unknown): value is BrowserArchiveReason {
  return typeof value === "string" && (ARCHIVE_REASON_VALUES as readonly string[]).includes(value);
}

function normalizePersistedEngine(value: unknown): BrowserEngine | undefined {
  // Upgrade persisted tabs from pre-CEF-only builds so they never render under retired
  // system-webview assumptions before their live CEF session reports state.
  if (value === "chromium" || value === "system") return "chromium";
  return undefined;
}

function sortSpaces(spaces: Readonly<Record<string, BrowserSpace>>): BrowserSpace[] {
  return Object.values(spaces).sort((left, right) => left.order - right.order || left.id.localeCompare(right.id));
}

function sortFolders(folders: Readonly<Record<string, BrowserFolder>>): BrowserFolder[] {
  return Object.values(folders).sort((left, right) => left.order - right.order || left.id.localeCompare(right.id));
}

function sortTabs(tabs: Iterable<BrowserStoreTab>): BrowserStoreTab[] {
  return [...tabs].sort((left, right) => left.order - right.order || left.browserId.localeCompare(right.browserId));
}

const LIVE_ONLY_TAB_KEYS: ReadonlySet<string> = new Set([
  "loading",
  "canGoBack",
  "canGoForward",
  "hydrationError",
  "agentControlled",
  "pendingRemoteNavigation",
  "dismissedRemoteNavigationUrl",
  "remotelyClosed",
  "playingMedia",
  "hasUnsavedInput",
]);

function sameWorktreeTag(a: BrowserWorktreeTag | undefined, b: BrowserWorktreeTag | undefined): boolean {
  if (a === b) return true;
  if (!a || !b) return false;
  return a.workspaceId === b.workspaceId && a.worktreePath === b.worktreePath && a.label === b.label;
}

function hasPersistedTabChange(prevTab: BrowserStoreTab, nextTab: BrowserStoreTab, registryMode: boolean): boolean {
  if (prevTab === nextTab) return false;
  if (prevTab.private && nextTab.private) return false;
  if (prevTab.private !== nextTab.private) return true;
  if (registryMode) {
    return prevTab.lastActiveAt !== nextTab.lastActiveAt || !sameWorktreeTag(prevTab.worktreeTag, nextTab.worktreeTag);
  }
  const prevRec = prevTab as unknown as Record<string, unknown>;
  const nextRec = nextTab as unknown as Record<string, unknown>;
  for (const key in nextRec) {
    if (LIVE_ONLY_TAB_KEYS.has(key)) continue;
    if (!Object.is(prevRec[key], nextRec[key])) return true;
  }
  for (const key in prevRec) {
    if (LIVE_ONLY_TAB_KEYS.has(key)) continue;
    if (!(key in nextRec) && prevRec[key] !== undefined) return true;
  }
  return false;
}

function hasPersistedStateChange(prev: BrowserStoreState | null, next: BrowserStoreState): boolean {
  if (prev === null) return true;
  if (
    prev.registryMode !== next.registryMode
    || prev.activeSpaceId !== next.activeSpaceId
    || prev.miniBrowserId !== next.miniBrowserId
    || prev.activeBrowserIdBySpace !== next.activeBrowserIdBySpace
    || prev.splitSecondaryBySpace !== next.splitSecondaryBySpace
    || prev.focusedBrowserIdBySpace !== next.focusedBrowserIdBySpace
    || prev.splitAttachments !== next.splitAttachments
    || prev.mru !== next.mru
    || prev.dismissedMediaSessionIds !== next.dismissedMediaSessionIds
    || prev.archive !== next.archive
  ) {
    return true;
  }
  const isRegistry = next.registryMode === "registry";
  if (!isRegistry && (prev.spaces !== next.spaces || prev.folders !== next.folders)) {
    return true;
  }
  if (prev.tabs === next.tabs) return false;
  for (const id in next.tabs) {
    const nextTab = next.tabs[id];
    const prevTab = prev.tabs[id];
    if (prevTab === nextTab) continue;
    if (!prevTab) {
      if (!nextTab.private) return true;
      continue;
    }
    if (hasPersistedTabChange(prevTab, nextTab, isRegistry)) return true;
  }
  for (const id in prev.tabs) {
    if (!(id in next.tabs) && !prev.tabs[id].private) return true;
  }
  return false;
}

/**
 * Drops the fields that mirror the host's live session (navigation state, load state, a failed
 * hydration, an agent acting on the tab) before writing to disk: they describe a webview or a
 * controller that will not exist after a restart, so persisting them would restore a tab that
 * claims to be loading - or broken, or agent controlled - while it is not.
 */
function withoutLiveState(tab: BrowserStoreTab): BrowserStoreTab {
  const persisted: BrowserStoreTab = { ...tab };
  delete persisted.loading;
  delete persisted.canGoBack;
  delete persisted.canGoForward;
  delete persisted.hydrationError;
  delete persisted.agentControlled;
  delete persisted.pendingRemoteNavigation;
  delete persisted.dismissedRemoteNavigationUrl;
  delete persisted.remotelyClosed;
  delete persisted.playingMedia;
  delete persisted.hasUnsavedInput;
  return persisted;
}

function isTabVisibleInState(state: BrowserStoreState, tab: BrowserStoreTab): boolean {
  const id = tab.browserId;
  if (state.miniBrowserId === id) return true;
  if (state.splitAttachments[id]) return true;
  if (state.activeBrowserIdBySpace[state.activeSpaceId] === id) return true;
  if (selectSplitSecondaryId(state, state.activeSpaceId) === id) return true;
  return false;
}

function computeTabProtectionSignals(
  state: BrowserStoreState,
  tab: BrowserStoreTab,
  extra?: Partial<TabProtectionSignals>,
): TabProtectionSignals {
  return {
    isVisible: extra?.isVisible ?? isTabVisibleInState(state, tab),
    isPlayingMedia: extra?.isPlayingMedia ?? Boolean(tab.playingMedia),
    hasUnsavedInput: extra?.hasUnsavedInput ?? Boolean(tab.hasUnsavedInput),
    isAgentDriven: extra?.isAgentDriven ?? Boolean(tab.agentControlled),
  };
}

function tabsInGroup(
  state: BrowserStoreState,
  spaceId: string,
  section: BrowserSection,
  folderId: string | undefined,
): BrowserStoreTab[] {
  return sortTabs(
    Object.values(state.tabs).filter((tab) => {
      if (tab.spaceId !== spaceId || tab.section !== section) return false;
      return section === "pinned" ? tab.folderId === folderId : tab.folderId === undefined;
    }),
  );
}

function clampIndex(index: number, length: number): number {
  if (!Number.isFinite(index)) return length;
  return Math.min(Math.max(Math.trunc(index), 0), length);
}

/** Identity of one ordered list (a section, or one folder inside Pinned). */
function groupOf(tab: BrowserStoreTab): string {
  return groupKey(tab.spaceId, tab.section, tab.folderId);
}

function groupKey(spaceId: string, section: BrowserSection, folderId: string | undefined): string {
  return `${spaceId}::${section}::${folderId ?? ""}`;
}

export function createDefaultBrowserState(spaceId: string = DEFAULT_SPACE_ID): BrowserStoreState {
  const space: BrowserSpace = { id: spaceId, name: DEFAULT_SPACE_NAME, color: DEFAULT_SPACE_COLOR, order: 0 };
  return {
    spaces: { [spaceId]: space },
    folders: {},
    tabs: {},
    archive: [],
    mru: [],
    activeSpaceId: spaceId,
    activeBrowserIdBySpace: {},
    miniBrowserId: null,
    splitAttachments: {},
    dismissedMediaSessionIds: [],
  };
}

function serializeBrowserState(state: BrowserStoreState): string {
  const nonPrivateTabs = sortTabs(Object.values(state.tabs).filter((tab) => !tab.private)).map(withoutLiveState);
  const persistedIds = new Set(nonPrivateTabs.map((tab) => tab.browserId));
  const archive = state.archive
    .filter((entry) => !entry.tab.private)
    .map((entry) => ({
      tab: withoutLiveState(entry.tab),
      archivedAt: entry.archivedAt,
      reason: entry.reason,
      ...(entry.closedOnMachine ? { closedOnMachine: entry.closedOnMachine } : {}),
    }));

  if (state.registryMode === "registry") {
    // Device-only state stays in `ferryx.browser.store:v1`; shared objects come from the daemon
    // registry, and private tabs stay strictly in memory.
    const splitAttachments: Record<string, BrowserSplitAttachment> = {};
    for (const [browserId, attachment] of Object.entries(state.splitAttachments)) {
      if (!state.tabs[browserId]?.private) splitAttachments[browserId] = attachment;
    }
    const activeBrowserIdBySpace: Record<string, string | null> = {};
    for (const [spaceId, browserId] of Object.entries(state.activeBrowserIdBySpace)) {
      activeBrowserIdBySpace[spaceId] = browserId && !state.tabs[browserId]?.private ? browserId : null;
    }
    const splitSecondaryBySpace: Record<string, string | null> = {};
    for (const [spaceId, browserId] of Object.entries(state.splitSecondaryBySpace ?? {})) {
      splitSecondaryBySpace[spaceId] = browserId && !state.tabs[browserId]?.private ? browserId : null;
    }
    const focusedBrowserIdBySpace: Record<string, string | null> = {};
    for (const [spaceId, browserId] of Object.entries(state.focusedBrowserIdBySpace ?? {})) {
      focusedBrowserIdBySpace[spaceId] = browserId && !state.tabs[browserId]?.private ? browserId : null;
    }
    const miniBrowserId = state.miniBrowserId && !state.tabs[state.miniBrowserId]?.private
      ? state.miniBrowserId
      : null;
    const localTabMeta: Record<string, PersistedLocalTabMeta> = {};
    for (const tab of nonPrivateTabs) {
      const meta: PersistedLocalTabMeta = {};
      if (Number.isFinite(tab.lastActiveAt)) meta.lastActiveAt = tab.lastActiveAt;
      if (tab.worktreeTag) meta.worktreeTag = tab.worktreeTag;
      if (meta.lastActiveAt !== undefined || meta.worktreeTag !== undefined) {
        localTabMeta[tab.browserId] = meta;
      }
    }
    return JSON.stringify({
      version: 1,
      registryBacked: true,
      activeSpaceId: state.activeSpaceId,
      activeBrowserIdBySpace,
      ...(Object.keys(splitSecondaryBySpace).length > 0 ? { splitSecondaryBySpace } : {}),
      ...(Object.keys(focusedBrowserIdBySpace).length > 0 ? { focusedBrowserIdBySpace } : {}),
      miniBrowserId,
      splitAttachments,
      mru: state.mru.filter((browserId) => !state.tabs[browserId]?.private).slice(0, MAX_MRU_ENTRIES),
      dismissedMediaSessionIds: [...state.dismissedMediaSessionIds],
      archive,
      localTabMeta,
    });
  }

  const splitAttachments: Record<string, BrowserSplitAttachment> = {};
  for (const [browserId, attachment] of Object.entries(state.splitAttachments)) {
    if (persistedIds.has(browserId)) splitAttachments[browserId] = attachment;
  }
  const activeBrowserIdBySpace: Record<string, string | null> = {};
  for (const [spaceId, browserId] of Object.entries(state.activeBrowserIdBySpace)) {
    if (!state.spaces[spaceId]) continue;
    activeBrowserIdBySpace[spaceId] = browserId && persistedIds.has(browserId) ? browserId : null;
  }
  const miniBrowserId = state.miniBrowserId && persistedIds.has(state.miniBrowserId) ? state.miniBrowserId : null;
  return JSON.stringify({
    version: 1,
    spaces: sortSpaces(state.spaces),
    folders: sortFolders(state.folders),
    tabs: nonPrivateTabs,
    archive,
    mru: state.mru.filter((browserId) => persistedIds.has(browserId)).slice(0, MAX_MRU_ENTRIES),
    activeSpaceId: state.spaces[state.activeSpaceId] ? state.activeSpaceId : sortSpaces(state.spaces)[0]?.id ?? DEFAULT_SPACE_ID,
    activeBrowserIdBySpace,
    miniBrowserId,
    splitAttachments,
    dismissedMediaSessionIds: [...state.dismissedMediaSessionIds],
  });
}

function parseOptionalStringMap(raw: unknown): Record<string, string | null> | undefined {
  const rec = asRecord(raw);
  if (!rec) return undefined;
  const out: Record<string, string | null> = {};
  for (const [key, value] of Object.entries(rec)) {
    if (!key) continue;
    out[key] = typeof value === "string" && value.trim().length > 0 ? value : null;
  }
  return Object.keys(out).length > 0 ? out : undefined;
}

/**
 * Rebuilds a store state from persisted JSON. Returns `null` for a missing or unusable blob so
 * the caller can fall back to the default store; malformed JSON is warned about, never thrown.
 */
function parseBrowserState(raw: string | null, storageStamp: number): ParsedBrowserStateResult | null {
  if (!raw) return null;
  let parsed: unknown;
  try {
    parsed = JSON.parse(raw);
  } catch (error) {
    console.warn("Unable to parse persisted browser store", error);
    return null;
  }
  const root = asRecord(parsed);
  if (!root) {
    console.warn("Ignoring persisted browser store: expected an object");
    return null;
  }

  if (root.registryBacked === true) {
    const base = createDefaultBrowserState();
    const activeSpaceId = readString(root.activeSpaceId) ?? base.activeSpaceId;
    const activeBrowserIdBySpace: Record<string, string | null> = {};
    for (const [spaceId, browserId] of Object.entries(asRecord(root.activeBrowserIdBySpace) ?? {})) {
      if (!spaceId) continue;
      activeBrowserIdBySpace[spaceId] = typeof browserId === "string" && browserId.trim().length > 0 ? browserId : null;
    }
    const splitSecondaryBySpace = parseOptionalStringMap(root.splitSecondaryBySpace);
    const focusedBrowserIdBySpace = parseOptionalStringMap(root.focusedBrowserIdBySpace);
    const miniBrowserId = readString(root.miniBrowserId) ?? null;
    const splitAttachments: Record<string, BrowserSplitAttachment> = {};
    for (const [browserId, candidate] of Object.entries(asRecord(root.splitAttachments) ?? {})) {
      const record = asRecord(candidate);
      const workspaceId = readString(record?.workspaceId);
      const tabId = readString(record?.tabId);
      const leafId = readString(record?.leafId);
      if (!browserId || !workspaceId || !tabId || !leafId) continue;
      splitAttachments[browserId] = { workspaceId, tabId, leafId };
    }
    const mru: string[] = [];
    for (const candidate of Array.isArray(root.mru) ? root.mru : []) {
      const id = readString(candidate);
      if (id && !mru.includes(id)) mru.push(id);
      if (mru.length >= MAX_MRU_ENTRIES) break;
    }
    const dismissedMediaSessionIds: string[] = [];
    for (const candidate of Array.isArray(root.dismissedMediaSessionIds) ? root.dismissedMediaSessionIds : []) {
      const sessionId = readString(candidate);
      if (sessionId && !dismissedMediaSessionIds.includes(sessionId)) dismissedMediaSessionIds.push(sessionId);
    }
    const archive: BrowserArchiveEntry[] = [];
    for (const candidate of Array.isArray(root.archive) ? root.archive : []) {
      const record = asRecord(candidate);
      if (!record) continue;
      const tab = normalizeTab(record.tab, base.spaces as Record<string, BrowserSpace>, {}, activeSpaceId, storageStamp, true);
      if (!tab || tab.private) continue;
      const closedOnMachine = readString(record.closedOnMachine);
      archive.push({
        tab,
        archivedAt: readFiniteNumber(record.archivedAt) ?? tab.lastActiveAt,
        reason: isArchiveReason(record.reason) ? record.reason : "closed",
        ...(closedOnMachine ? { closedOnMachine } : {}),
      });
    }
    const localTabMeta: Record<string, PersistedLocalTabMeta> = {};
    for (const [tabId, candidate] of Object.entries(asRecord(root.localTabMeta) ?? {})) {
      const rec = asRecord(candidate);
      if (!tabId || !rec) continue;
      const meta: PersistedLocalTabMeta = {};
      const lastActiveAt = readFiniteNumber(rec.lastActiveAt);
      if (lastActiveAt !== undefined) meta.lastActiveAt = lastActiveAt;
      const wt = asRecord(rec.worktreeTag);
      const workspaceId = readString(wt?.workspaceId);
      const worktreePath = readString(wt?.worktreePath);
      if (workspaceId && worktreePath) {
        const label = readString(wt?.label);
        meta.worktreeTag = { workspaceId, worktreePath, ...(label ? { label } : {}) };
      }
      if (meta.lastActiveAt !== undefined || meta.worktreeTag !== undefined) {
        localTabMeta[tabId] = meta;
      }
    }
    return {
      state: {
        ...base,
        activeSpaceId,
        activeBrowserIdBySpace,
        ...(splitSecondaryBySpace ? { splitSecondaryBySpace } : {}),
        ...(focusedBrowserIdBySpace ? { focusedBrowserIdBySpace } : {}),
        miniBrowserId,
        splitAttachments,
        mru,
        dismissedMediaSessionIds,
        archive,
      },
      localTabMeta,
    };
  }

  const spaces: Record<string, BrowserSpace> = {};
  for (const candidate of Array.isArray(root.spaces) ? root.spaces : []) {
    const record = asRecord(candidate);
    const id = readString(record?.id);
    if (!record || !id) continue;
    spaces[id] = {
      id,
      name: readString(record.name) ?? id,
      color: readString(record.color) ?? DEFAULT_SPACE_COLOR,
      icon: isSpaceIdentityIcon(record.icon) ? record.icon : undefined,
      profileId: readString(record.profileId),
      order: readFiniteNumber(record.order) ?? Object.keys(spaces).length,
    };
  }
  if (Object.keys(spaces).length === 0) {
    console.warn("Ignoring persisted browser store: no usable Spaces");
    return null;
  }
  const activeSpaceIdCandidate = readString(root.activeSpaceId);
  const activeSpaceId = activeSpaceIdCandidate && spaces[activeSpaceIdCandidate]
    ? activeSpaceIdCandidate
    : sortSpaces(spaces)[0].id;

  const folders: Record<string, BrowserFolder> = {};
  for (const candidate of Array.isArray(root.folders) ? root.folders : []) {
    const record = asRecord(candidate);
    const id = readString(record?.id);
    const spaceId = readString(record?.spaceId);
    if (!record || !id || !spaceId || !spaces[spaceId]) continue;
    folders[id] = {
      id,
      spaceId,
      name: readString(record.name) ?? id,
      parentId: readString(record.parentId),
      order: readFiniteNumber(record.order) ?? Object.keys(folders).length,
    };
  }
  for (const folder of Object.values(folders)) {
    if (folder.parentId && !folders[folder.parentId]) delete folders[folder.id].parentId;
  }

  const tabs: Record<string, BrowserStoreTab> = {};
  for (const candidate of Array.isArray(root.tabs) ? root.tabs : []) {
    const tab = normalizeTab(candidate, spaces, folders, activeSpaceId, storageStamp);
    if (tab && !tab.private) tabs[tab.browserId] = tab;
  }
  for (const tab of Object.values(tabs)) {
    if (tab.folderId && !folders[tab.folderId]) delete tabs[tab.browserId].folderId;
  }

  const archive: BrowserArchiveEntry[] = [];
  for (const candidate of Array.isArray(root.archive) ? root.archive : []) {
    const record = asRecord(candidate);
    if (!record) continue;
    const tab = normalizeTab(record.tab, spaces, folders, activeSpaceId, storageStamp);
    if (!tab || tab.private) continue;
    const closedOnMachine = readString(record.closedOnMachine);
    archive.push({
      tab,
      archivedAt: readFiniteNumber(record.archivedAt) ?? tab.lastActiveAt,
      reason: isArchiveReason(record.reason) ? record.reason : "closed",
      ...(closedOnMachine ? { closedOnMachine } : {}),
    });
  }

  const mru: string[] = [];
  for (const candidate of Array.isArray(root.mru) ? root.mru : []) {
    const browserId = readString(candidate);
    if (browserId && tabs[browserId] && !mru.includes(browserId)) mru.push(browserId);
    if (mru.length >= MAX_MRU_ENTRIES) break;
  }

  const activeBrowserIdBySpace: Record<string, string | null> = {};
  for (const [spaceId, browserId] of Object.entries(asRecord(root.activeBrowserIdBySpace) ?? {})) {
    if (!spaces[spaceId]) continue;
    activeBrowserIdBySpace[spaceId] =
      typeof browserId === "string" && tabs[browserId]?.spaceId === spaceId ? browserId : null;
  }

  const miniBrowserId = readString(root.miniBrowserId);
  const splitAttachments: Record<string, BrowserSplitAttachment> = {};
  for (const [browserId, candidate] of Object.entries(asRecord(root.splitAttachments) ?? {})) {
    if (!tabs[browserId]) continue;
    const record = asRecord(candidate);
    const workspaceId = readString(record?.workspaceId);
    const tabId = readString(record?.tabId);
    const leafId = readString(record?.leafId);
    if (!workspaceId || !tabId || !leafId) continue;
    splitAttachments[browserId] = { workspaceId, tabId, leafId };
  }

  const dismissedMediaSessionIds: string[] = [];
  for (const candidate of Array.isArray(root.dismissedMediaSessionIds) ? root.dismissedMediaSessionIds : []) {
    const sessionId = readString(candidate);
    if (sessionId && !dismissedMediaSessionIds.includes(sessionId)) dismissedMediaSessionIds.push(sessionId);
  }

  return {
    state: {
      spaces,
      folders,
      tabs,
      archive,
      mru,
      activeSpaceId,
      activeBrowserIdBySpace,
      miniBrowserId: miniBrowserId && tabs[miniBrowserId] ? miniBrowserId : null,
      splitAttachments,
      dismissedMediaSessionIds,
    },
  };
}

function normalizeTab(
  candidate: unknown,
  spaces: Record<string, BrowserSpace>,
  folders: Record<string, BrowserFolder>,
  fallbackSpaceId: string,
  fallbackTimestamp: number,
  preserveUnknownSpace = false,
): BrowserStoreTab | null {
  const record = asRecord(candidate);
  const browserId = readString(record?.browserId);
  if (!record || !browserId) return null;
  const spaceId = readString(record.spaceId);
  const tab: BrowserStoreTab = {
    browserId,
    spaceId: spaceId && (preserveUnknownSpace || spaces[spaceId]) ? spaceId : fallbackSpaceId,
    url: readString(record.url) ?? "about:blank",
    title: readString(record.title) ?? "",
    section: isSection(record.section) ? record.section : "today",
    order: readFiniteNumber(record.order) ?? 0,
    lastActiveAt: readFiniteNumber(record.lastActiveAt) ?? fallbackTimestamp,
    private: record.private === true || isPrivateBrowserProfileId(readString(record.profileId)),
    // An older build persisted the mark; whoever was acting then is gone after a restart.
    agentControlled: false,
    suspended: record.suspended === true,
    profileId: readString(record.profileId),
  };
  const tabId = readString(record.tabId);
  if (tabId) tab.tabId = tabId;
  const originMachineId = readString(record.originMachineId);
  if (originMachineId) tab.originMachineId = originMachineId;
  const faviconUrl = readString(record.faviconUrl);
  if (faviconUrl) tab.faviconUrl = faviconUrl;
  const folderId = readString(record.folderId);
  if (folderId && folders[folderId]?.spaceId === tab.spaceId && tab.section === "pinned") tab.folderId = folderId;
  const persistedEngine = normalizePersistedEngine(record.engine);
  if (persistedEngine) tab.engine = persistedEngine;
  const worktreeTag = asRecord(record.worktreeTag);
  const workspaceId = readString(worktreeTag?.workspaceId);
  const worktreePath = readString(worktreeTag?.worktreePath);
  if (workspaceId && worktreePath) {
    const tag: BrowserWorktreeTag = { workspaceId, worktreePath };
    const label = readString(worktreeTag?.label);
    if (label) tag.label = label;
    tab.worktreeTag = tag;
  }
  return tab;
}

function sortProfiles(profiles: Readonly<Record<string, BrowserSharedProfile>>): BrowserSharedProfile[] {
  return Object.values(profiles).sort((left, right) => {
    const lDef = left.id === DEFAULT_PROFILE_ID ? 0 : 1;
    const rDef = right.id === DEFAULT_PROFILE_ID ? 0 : 1;
    if (lDef !== rDef) return lDef - rDef;
    return left.order - right.order || left.id.localeCompare(right.id);
  });
}

function sanitizeSafeDirId(value: string): string {
  const cleaned = value
    .trim()
    .toLowerCase()
    .replace(/[^a-z0-9._-]+/g, "-")
    .replace(/^[^a-z0-9]+/, "")
    .slice(0, 64);
  return cleaned && cleaned !== "private" ? cleaned : "profile";
}

function isTabPrivate(tab: Pick<BrowserStoreTab, "private" | "profileId"> | undefined): boolean {
  return Boolean(tab && (tab.private || isPrivateBrowserProfileId(tab.profileId)));
}

function resolveTabKeyFromState(state: BrowserStoreState, id: string): string | null {
  if (state.tabs[id]) return id;
  for (const [key, tab] of Object.entries(state.tabs)) {
    if (tab.liveBrowserId === id || tab.tabId === id) return key;
  }
  return null;
}

function mergePrivateTabsIntoRollback(
  rollbackState: BrowserStoreState,
  currentState: BrowserStoreState,
  refusal: BrowserRegistryRefusal,
): BrowserStoreState {
  const tabs: Record<string, BrowserStoreTab> = { ...rollbackState.tabs };
  const fallbackSpaceId = rollbackState.spaces[rollbackState.activeSpaceId]
    ? rollbackState.activeSpaceId
    : sortSpaces(rollbackState.spaces)[0]?.id ?? DEFAULT_SPACE_ID;
  for (const [key, tab] of Object.entries(currentState.tabs)) {
    if (!isTabPrivate(tab)) continue;
    tabs[key] = rollbackState.spaces[tab.spaceId] ? tab : { ...tab, spaceId: fallbackSpaceId };
  }
  return {
    ...rollbackState,
    tabs,
    lastRegistryError: refusal,
  };
}

export function createBrowserStore(options: BrowserStoreOptions = {}): BrowserStore {
  const now = options.now ?? (() => Date.now());
  const hasCustomCreateId = options.createId !== undefined;
  const createId = options.createId
    ?? ((prefix: string) => `${prefix}-${Math.random().toString(36).slice(2, 10)}`);
  const resolveStorage = (): Storage | null => (options.storage === undefined ? defaultStorage() : options.storage);

  let state: BrowserStoreState | null = options.initialState ?? null;
  let restoredLocalTabMeta: Record<string, PersistedLocalTabMeta> = {};
  const listeners = new Set<(next: BrowserStoreState) => void>();

  // Registry synchronization state (inactive until `attachRegistry` connects to a `browserRegistryV1` daemon).
  let registryBridge: BrowserRegistryBridge | null = null;
  let registryRevision: number | undefined;
  let inFlightOps = 0;
  let opQueue: Promise<void> = Promise.resolve();
  const syncedTabIds = new Set<string>();
  const locallyClosedTabIds = new Set<string>();

  function allocateSharedId(prefix: string): string {
    if (registryBridge !== null && !hasCustomCreateId) return createRegistryUuid();
    return createId(prefix);
  }

  function getState(): BrowserStoreState {
    if (state === null) {
      const storage = resolveStorage();
      let raw: string | null = null;
      try {
        raw = storage?.getItem(BROWSER_STORE_STORAGE_KEY) ?? null;
      } catch {
        raw = null;
      }
      const parsed = parseBrowserState(raw, now());
      if (parsed) {
        state = parsed.state;
        restoredLocalTabMeta = parsed.localTabMeta ?? {};
      } else {
        state = createDefaultBrowserState();
        restoredLocalTabMeta = {};
      }
    }
    return state;
  }

  const persistDebounceMs = options.persistDebounceMs ?? (options.storage === undefined ? 150 : 0);
  let pendingPersistState: BrowserStoreState | null = null;
  let persistTimer: ReturnType<typeof setTimeout> | null = null;
  let unloadListenersAttached = false;
  let lastPersistedJson: string | null = null;

  function persistNow(next: BrowserStoreState): void {
    const storage = resolveStorage();
    if (!storage) return;
    try {
      const serialized = serializeBrowserState(next);
      if (serialized === lastPersistedJson) return;
      storage.setItem(BROWSER_STORE_STORAGE_KEY, serialized);
      lastPersistedJson = serialized;
    } catch (error) {
      console.warn("Unable to persist browser store", error);
    }
  }

  function flushPersist(): void {
    if (persistTimer !== null) {
      clearTimeout(persistTimer);
      persistTimer = null;
    }
    if (pendingPersistState !== null) {
      const toWrite = pendingPersistState;
      pendingPersistState = null;
      persistNow(toWrite);
    }
  }

  function attachUnloadFlushOnce(): void {
    if (unloadListenersAttached || typeof window === "undefined") return;
    unloadListenersAttached = true;
    window.addEventListener("beforeunload", flushPersist);
    window.addEventListener("pagehide", flushPersist);
    if (typeof document !== "undefined") {
      document.addEventListener("visibilitychange", () => {
        if (document.visibilityState === "hidden") flushPersist();
      });
    }
  }

  function schedulePersist(next: BrowserStoreState): void {
    if (persistDebounceMs <= 0) {
      pendingPersistState = null;
      persistNow(next);
      return;
    }
    pendingPersistState = next;
    attachUnloadFlushOnce();
    if (persistTimer === null) {
      persistTimer = setTimeout(() => {
        persistTimer = null;
        flushPersist();
      }, persistDebounceMs);
    }
  }

  function commit(next: BrowserStoreState): void {
    if (next === state) return;
    const prev = state;
    state = next;
    if (hasPersistedStateChange(prev, next)) {
      schedulePersist(next);
    }
    for (const listener of listeners) listener(next);
  }

  function setState(updater: (prev: BrowserStoreState) => BrowserStoreState): void {
    commit(updater(getState()));
  }

  function subscribe(listener: (next: BrowserStoreState) => void): () => void {
    listeners.add(listener);
    return () => {
      listeners.delete(listener);
    };
  }

  function reapUnprotectedRemotelyClosedTabs(
    candidate: BrowserStoreState,
  ): {
    state: BrowserStoreState;
    reaped: Array<{ entry: BrowserArchiveEntry; liveBrowserId?: string }>;
  } {
    const toReap: BrowserStoreTab[] = [];
    for (const tab of Object.values(candidate.tabs)) {
      if (!tab.remotelyClosed) continue;
      const signals = computeTabProtectionSignals(
        candidate,
        tab,
        registryBridge?.getTabProtectionSignals?.(tab),
      );
      if (!isTabProtectedFromRemoteClose(signals)) {
        toReap.push(tab);
      }
    }
    if (toReap.length === 0) return { state: candidate, reaped: [] };

    const removedIds = new Set(toReap.map((tab) => tab.browserId));
    const tabs: Record<string, BrowserStoreTab> = {};
    for (const [id, tab] of Object.entries(candidate.tabs)) {
      if (!removedIds.has(id)) tabs[id] = tab;
    }
    const splitAttachments: Record<string, BrowserSplitAttachment> = {};
    for (const [id, attachment] of Object.entries(candidate.splitAttachments)) {
      if (!removedIds.has(id)) splitAttachments[id] = attachment;
    }
    const activeBrowserIdBySpace: Record<string, string | null> = {};
    for (const [spaceId, id] of Object.entries(candidate.activeBrowserIdBySpace)) {
      activeBrowserIdBySpace[spaceId] = id && removedIds.has(id) ? null : id;
    }
    const splitSecondaryBySpace = candidate.splitSecondaryBySpace ? { ...candidate.splitSecondaryBySpace } : undefined;
    if (splitSecondaryBySpace) {
      for (const [spaceId, id] of Object.entries(splitSecondaryBySpace)) {
        if (id && removedIds.has(id)) splitSecondaryBySpace[spaceId] = null;
      }
    }
    const focusedBrowserIdBySpace = candidate.focusedBrowserIdBySpace ? { ...candidate.focusedBrowserIdBySpace } : undefined;
    if (focusedBrowserIdBySpace) {
      for (const [spaceId, id] of Object.entries(focusedBrowserIdBySpace)) {
        if (id && removedIds.has(id)) {
          focusedBrowserIdBySpace[spaceId] = activeBrowserIdBySpace[spaceId] ?? null;
        }
      }
    }
    const existingArchived = new Set(candidate.archive.map((entry) => entry.tab.browserId));
    const reaped: Array<{ entry: BrowserArchiveEntry; liveBrowserId?: string }> = [];
    const newArchiveEntries: BrowserArchiveEntry[] = [];
    for (const tab of toReap) {
      const closed = tab.remotelyClosed!;
      const entry: BrowserArchiveEntry = {
        tab: withoutLiveState(tab),
        archivedAt: closed.closedAt || now(),
        reason: "remote-closed",
        closedOnMachine: closed.machineName,
      };
      if (!existingArchived.has(tab.browserId)) {
        newArchiveEntries.push(entry);
        existingArchived.add(tab.browserId);
      }
      reaped.push({
        entry,
        liveBrowserId: tab.liveBrowserId ?? (tab.state === "live" ? tab.browserId : undefined),
      });
    }
    return {
      state: {
        ...candidate,
        tabs,
        splitAttachments,
        activeBrowserIdBySpace,
        ...(splitSecondaryBySpace ? { splitSecondaryBySpace } : {}),
        ...(focusedBrowserIdBySpace ? { focusedBrowserIdBySpace } : {}),
        mru: candidate.mru.filter((id) => !removedIds.has(id)),
        miniBrowserId: candidate.miniBrowserId && removedIds.has(candidate.miniBrowserId) ? null : candidate.miniBrowserId,
        archive: newArchiveEntries.length > 0 ? [...newArchiveEntries, ...candidate.archive] : candidate.archive,
      },
      reaped,
    };
  }

  function hydrateFromRegistrySnapshot(
    snapshot: BrowserRegistrySnapshot,
    hydrateOptions?: HydrateFromRegistrySnapshotOptions,
  ): void {
    const prev = getState();
    const localDeviceId = hydrateOptions?.localDeviceId ?? registryBridge?.localDeviceId ?? prev.localMachineId;
    const deviceNames = hydrateOptions?.deviceNames ?? registryBridge?.getDeviceNames?.() ?? prev.deviceNames ?? {};
    if (snapshot.unchanged || !snapshot.projected) {
      registryRevision = snapshot.revision;
      if (
        prev.registryRevision !== snapshot.revision
        || prev.registryMode !== "registry"
        || (localDeviceId && prev.localMachineId !== localDeviceId)
      ) {
        commit({
          ...prev,
          registryMode: "registry",
          registryRevision: snapshot.revision,
          ...(localDeviceId ? { localMachineId: localDeviceId } : {}),
          ...(Object.keys(deviceNames).length > 0 ? { deviceNames } : {}),
        });
      }
      return;
    }

    registryRevision = snapshot.revision;
    const projected = snapshot.projected;

    // 1. Shared profiles (never `private`).
    const profiles: Record<string, BrowserSharedProfile> = {};
    projected.profiles.forEach((profile, index) => {
      if (isPrivateBrowserProfileId(profile.profileId)) return;
      profiles[profile.profileId] = {
        id: profile.profileId,
        name: profile.name,
        ...(profile.color ? { color: profile.color } : {}),
        ...(profile.icon ? { icon: profile.icon } : {}),
        order: index,
        rank: profile.rank,
      };
    });
    if (!profiles[DEFAULT_PROFILE_ID]) {
      profiles[DEFAULT_PROFILE_ID] = { id: DEFAULT_PROFILE_ID, name: DEFAULT_PROFILE_NAME, order: 0, rank: "" };
    }

    // 2. Shared spaces.
    const spaces: Record<string, BrowserSpace> = {};
    projected.spaces.forEach((space, index) => {
      spaces[space.spaceId] = {
        id: space.spaceId,
        name: space.name,
        color: space.color || DEFAULT_SPACE_COLOR,
        ...(isSpaceIdentityIcon(space.icon) ? { icon: space.icon } : {}),
        profileId: space.profileId,
        order: index,
        rank: space.rank,
      };
    });
    if (Object.keys(spaces).length === 0) {
      spaces[DEFAULT_SPACE_ID] = {
        id: DEFAULT_SPACE_ID,
        name: DEFAULT_SPACE_NAME,
        color: DEFAULT_SPACE_COLOR,
        profileId: DEFAULT_PROFILE_ID,
        order: 0,
        rank: rankInitial(),
      };
    }
    const orderedSpaces = sortSpaces(spaces);
    const fallbackSpaceId = orderedSpaces[0].id;

    // 3. Shared folders.
    const folders: Record<string, BrowserFolder> = {};
    const folderOrderByParent = new Map<string, number>();
    for (const folder of projected.folders) {
      const spaceId = spaces[folder.spaceId] ? folder.spaceId : fallbackSpaceId;
      const key = `${spaceId}::${folder.parentId ?? ""}`;
      const order = folderOrderByParent.get(key) ?? 0;
      folderOrderByParent.set(key, order + 1);
      folders[folder.folderId] = {
        id: folder.folderId,
        spaceId,
        name: folder.name,
        ...(folder.parentId ? { parentId: folder.parentId } : {}),
        order,
        rank: folder.rank,
      };
    }

    // 4. Device-local runtime instances and `"Agents"` group.
    const instancesByTabId = new Map<string, TabInstance>();
    const agentTabs: BrowserAgentTab[] = [];
    const seenAgentTabIds = new Set<string>();
    for (const inst of snapshot.instances ?? []) {
      if (inst.isAgentTab) {
        if (!seenAgentTabIds.has(inst.tabId)) {
          seenAgentTabIds.add(inst.tabId);
          agentTabs.push({
            tabId: inst.tabId,
            browserId: inst.browserId,
            owner: inst.owner,
            state: inst.state,
            ...(inst.profileId ? { profileId: inst.profileId } : {}),
            ...(inst.url ? { url: inst.url } : {}),
            ...(inst.title ? { title: inst.title } : {}),
            updatedAt: inst.updatedAt,
          });
        }
        continue;
      }
      instancesByTabId.set(inst.tabId, inst);
    }
    for (const inst of snapshot.agentTabs ?? []) {
      if (seenAgentTabIds.has(inst.tabId)) continue;
      seenAgentTabIds.add(inst.tabId);
      agentTabs.push({
        tabId: inst.tabId,
        browserId: inst.browserId,
        owner: inst.owner,
        state: inst.state,
        ...(inst.profileId ? { profileId: inst.profileId } : {}),
        ...(inst.url ? { url: inst.url } : {}),
        ...(inst.title ? { title: inst.title } : {}),
        updatedAt: inst.updatedAt,
      });
    }

    // 5. Shared tabs keyed by `tabId`, carrying local `liveBrowserId` when live.
    const nextTabs: Record<string, BrowserStoreTab> = {};
    const groupOrderCounter = new Map<string, number>();
    const nextSyncedIds = new Set<string>();
    for (const ptab of projected.tabs) {
      if (isPrivateBrowserProfileId(ptab.profileId)) continue;
      const spaceId = spaces[ptab.spaceId] ? ptab.spaceId : fallbackSpaceId;
      const folderId = ptab.section === "pinned" && ptab.folderId && folders[ptab.folderId]?.spaceId === spaceId
        ? ptab.folderId
        : undefined;
      const orderGroupKey = ptab.section === "favorite"
        ? "favorite"
        : groupKey(spaceId, ptab.section, folderId);
      const order = groupOrderCounter.get(orderGroupKey) ?? 0;
      groupOrderCounter.set(orderGroupKey, order + 1);

      const prevTab = prev.tabs[ptab.tabId];
      const localMeta = restoredLocalTabMeta[ptab.tabId];
      const inst = instancesByTabId.get(ptab.tabId);
      const isLive = inst?.state === "live";

      // Non-intrusive remote navigation: a LIVE page is NEVER navigated under the user.
      // Instead, keep the live tab's current URL/title and surface a non-blocking
      // "Newer address from <machine>" banner with a Go button. Sleeping tabs update silently.
      const contentDeviceId = ptab.contentStamp?.deviceId;
      const isRemoteNavOnLiveTab = isLive
        && Boolean(prevTab)
        && prevTab.url !== ptab.url
        && (!localDeviceId || (Boolean(contentDeviceId) && contentDeviceId !== localDeviceId));
      const pendingRemoteNavigation = isRemoteNavOnLiveTab
        ? resolveRemoteNavigationForLiveTab({
            localLiveUrl: prevTab.url,
            incomingSharedUrl: ptab.url,
            incomingTitle: ptab.title,
            sourceMachineId: contentDeviceId,
            sourceMachineName: (contentDeviceId && deviceNames[contentDeviceId]) || contentDeviceId,
            dismissedUrl: prevTab.dismissedRemoteNavigationUrl,
            now: ptab.contentStamp?.wallMs || now(),
          })
        : null;
      const preservedDismissedUrl = isRemoteNavOnLiveTab && prevTab.dismissedRemoteNavigationUrl === ptab.url
        ? prevTab.dismissedRemoteNavigationUrl
        : undefined;

      const tab: BrowserStoreTab = {
        browserId: ptab.tabId,
        tabId: ptab.tabId,
        ...(isLive && inst?.browserId ? { liveBrowserId: inst.browserId } : {}),
        state: isLive ? "live" : "asleep",
        ...(inst ? { instanceOwner: inst.owner } : {}),
        spaceId,
        profileId: ptab.profileId,
        section: ptab.section,
        ...(folderId ? { folderId } : {}),
        order,
        rank: ptab.rank,
        url: isRemoteNavOnLiveTab ? prevTab.url : ptab.url,
        title: isRemoteNavOnLiveTab ? prevTab.title : ptab.title,
        ...(ptab.faviconUrl ? { faviconUrl: ptab.faviconUrl } : {}),
        ...(ptab.engineHint === "system" || ptab.engineHint === "chromium" ? { engine: "chromium" as const } : {}),
        ...(ptab.originMachineId ? { originMachineId: ptab.originMachineId } : {}),
        ...(ptab.originWorkspaceKey ? { originWorkspaceKey: ptab.originWorkspaceKey } : {}),
        ...(ptab.pageState
          ? {
              pageState: {
                scrollX: ptab.pageState.scrollX,
                scrollY: ptab.pageState.scrollY,
                zoom: ptab.pageState.zoom,
                forUrl: ptab.pageState.forUrl,
              },
            }
          : {}),
        lastActiveAt: prevTab?.lastActiveAt ?? localMeta?.lastActiveAt ?? ptab.createdAt ?? now(),
        suspended: !isLive,
        private: false,
        agentControlled: prevTab?.agentControlled ?? false,
        ...(pendingRemoteNavigation ? { pendingRemoteNavigation } : {}),
        ...(preservedDismissedUrl ? { dismissedRemoteNavigationUrl: preservedDismissedUrl } : {}),
      };
      const worktreeTag = prevTab?.worktreeTag ?? localMeta?.worktreeTag;
      if (worktreeTag) tab.worktreeTag = worktreeTag;
      if (isLive && prevTab) {
        if (typeof prevTab.loading === "boolean") tab.loading = prevTab.loading;
        if (typeof prevTab.canGoBack === "boolean") tab.canGoBack = prevTab.canGoBack;
        if (typeof prevTab.canGoForward === "boolean") tab.canGoForward = prevTab.canGoForward;
        if (prevTab.hydrationError) tab.hydrationError = prevTab.hydrationError;
        if (typeof prevTab.playingMedia === "boolean") tab.playingMedia = prevTab.playingMedia;
        if (typeof prevTab.hasUnsavedInput === "boolean") tab.hasUnsavedInput = prevTab.hasUnsavedInput;
      }
      nextTabs[ptab.tabId] = tab;
      nextSyncedIds.add(ptab.tabId);
    }

    // Preserve running session's private tabs strictly in memory (never written anywhere).
    const rawTabs = snapshot.rawState?.tabs ?? {};
    for (const [key, prevTab] of Object.entries(prev.tabs)) {
      if (nextTabs[key]) continue;
      if (isTabPrivate(prevTab)) {
        nextTabs[key] = spaces[prevTab.spaceId] ? prevTab : { ...prevTab, spaceId: fallbackSpaceId };
        continue;
      }
      // Keep unsynced local-only tabs (e.g. `about:blank` or `file://`) unless closed in registry.
      if (!syncedTabIds.has(key) && !rawTabs[key]?.closedStamp && !isSyncableSharedTabUrl(prevTab.url)) {
        nextTabs[key] = spaces[prevTab.spaceId] ? prevTab : { ...prevTab, spaceId: fallbackSpaceId };
      }
    }

    // 6. Safe remote close rules:
    //    - Sleeping and hidden unprotected tabs are removed at once into local archive with an Undo toast.
    //    - Live tabs that are visible, playing media, have unsaved input, or are agent-driven STAY open
    //      marked "Closed on <machine>" until the user leaves/closes them or keeps them (new tabId).
    const archivedIds = new Set(prev.archive.map((entry) => entry.tab.browserId));
    const newlyArchived: BrowserArchiveEntry[] = [];
    const removedRemoteEvents: Array<{ entry: BrowserArchiveEntry; liveBrowserId?: string }> = [];
    for (const prevTab of Object.values(prev.tabs)) {
      if (isTabPrivate(prevTab) || nextTabs[prevTab.browserId] || archivedIds.has(prevTab.browserId)) continue;
      const closedStamp = rawTabs[prevTab.browserId]?.closedStamp;
      if (!closedStamp && !prevTab.remotelyClosed) continue;
      if (closedStamp) {
        const closedByLocal = locallyClosedTabIds.has(prevTab.browserId)
          || (Boolean(localDeviceId) && closedStamp.deviceId === localDeviceId);
        if (closedByLocal) continue;
      }
      const machineLabel = prevTab.remotelyClosed?.machineName
        || (closedStamp?.deviceId && deviceNames[closedStamp.deviceId])
        || closedStamp?.deviceId
        || "another device";
      const isLive = prevTab.state === "live" || (prevTab.state === undefined && !prevTab.suspended);
      const extraSignals = hydrateOptions?.getProtectionSignals?.(prevTab)
        ?? registryBridge?.getTabProtectionSignals?.(prevTab);
      const signals = computeTabProtectionSignals(prev, prevTab, extraSignals);
      if (isLive && isTabProtectedFromRemoteClose(signals)) {
        const keptSpaceId = spaces[prevTab.spaceId] ? prevTab.spaceId : fallbackSpaceId;
        const keptFolderId = prevTab.section === "pinned"
          && prevTab.folderId
          && folders[prevTab.folderId]?.spaceId === keptSpaceId
          ? prevTab.folderId
          : undefined;
        const kept: BrowserStoreTab = {
          ...prevTab,
          spaceId: keptSpaceId,
          remotelyClosed: prevTab.remotelyClosed ?? {
            machineName: machineLabel,
            ...(closedStamp?.deviceId ? { machineId: closedStamp.deviceId } : {}),
            closedAt: closedStamp?.wallMs || now(),
          },
        };
        if (keptFolderId) kept.folderId = keptFolderId;
        else delete kept.folderId;
        nextTabs[prevTab.browserId] = kept;
        continue;
      }
      const archiveEntry: BrowserArchiveEntry = {
        tab: withoutLiveState(prevTab),
        archivedAt: prevTab.remotelyClosed?.closedAt ?? closedStamp?.wallMs ?? now(),
        reason: "remote-closed",
        closedOnMachine: machineLabel,
      };
      newlyArchived.push(archiveEntry);
      removedRemoteEvents.push({
        entry: archiveEntry,
        liveBrowserId: isLive ? (prevTab.liveBrowserId ?? prevTab.browserId) : undefined,
      });
      archivedIds.add(prevTab.browserId);
    }

    syncedTabIds.clear();
    for (const id of nextSyncedIds) syncedTabIds.add(id);

    // 7. Reconcile device-only state against the new spaces & tabs (preserving private tabs).
    const activeSpaceId = spaces[prev.activeSpaceId] ? prev.activeSpaceId : fallbackSpaceId;
    const activeBrowserIdBySpace: Record<string, string | null> = {};
    for (const [spaceId, browserId] of Object.entries(prev.activeBrowserIdBySpace)) {
      if (!spaces[spaceId]) continue;
      activeBrowserIdBySpace[spaceId] = browserId && nextTabs[browserId]?.spaceId === spaceId ? browserId : null;
    }
    let splitSecondaryBySpace: Record<string, string | null> | undefined;
    if (prev.splitSecondaryBySpace) {
      splitSecondaryBySpace = {};
      for (const [spaceId, browserId] of Object.entries(prev.splitSecondaryBySpace)) {
        if (!spaces[spaceId]) continue;
        splitSecondaryBySpace[spaceId] = browserId && nextTabs[browserId]?.spaceId === spaceId ? browserId : null;
      }
    }
    let focusedBrowserIdBySpace: Record<string, string | null> | undefined;
    if (prev.focusedBrowserIdBySpace) {
      focusedBrowserIdBySpace = {};
      for (const [spaceId, browserId] of Object.entries(prev.focusedBrowserIdBySpace)) {
        if (!spaces[spaceId]) continue;
        focusedBrowserIdBySpace[spaceId] = browserId && nextTabs[browserId]?.spaceId === spaceId
          ? browserId
          : activeBrowserIdBySpace[spaceId] ?? null;
      }
    }
    const splitAttachments: Record<string, BrowserSplitAttachment> = {};
    for (const [browserId, attachment] of Object.entries(prev.splitAttachments)) {
      if (nextTabs[browserId]) splitAttachments[browserId] = attachment;
    }
    const mru = prev.mru.filter((id) => Boolean(nextTabs[id])).slice(0, MAX_MRU_ENTRIES);
    const miniBrowserId = prev.miniBrowserId && nextTabs[prev.miniBrowserId] ? prev.miniBrowserId : null;
    const profileDirs = snapshot.profileDirs ? { ...snapshot.profileDirs } : (prev.profileDirs ?? {});

    commit({
      ...prev,
      profiles,
      profileDirs,
      agentTabs,
      spaces,
      folders,
      tabs: nextTabs,
      archive: newlyArchived.length > 0 ? [...newlyArchived, ...prev.archive] : prev.archive,
      mru,
      activeSpaceId,
      activeBrowserIdBySpace,
      ...(splitSecondaryBySpace ? { splitSecondaryBySpace } : {}),
      ...(focusedBrowserIdBySpace ? { focusedBrowserIdBySpace } : {}),
      miniBrowserId,
      splitAttachments,
      registryMode: "registry",
      registryRevision: snapshot.revision,
      ...(localDeviceId ? { localMachineId: localDeviceId } : {}),
      ...(Object.keys(deviceNames).length > 0 ? { deviceNames } : {}),
    });

    const notifyRemoteClosed = hydrateOptions?.onRemoteTabClosed ?? registryBridge?.onRemoteTabClosed;
    for (const item of removedRemoteEvents) {
      notifyRemoteClosed?.(item.entry, item.liveBrowserId);
    }
  }

  function enqueueRegistryTx(
    rollbackState: BrowserStoreState,
    ops: BrowserRegistryOp[],
    hooks?: { onRollback?: () => void; onCommit?: (result: BrowserRegistryApplyResult) => void },
  ): void {
    const bridge = registryBridge;
    if (!bridge || ops.length === 0) return;

    inFlightOps += 1;
    opQueue = opQueue.then(async () => {
      try {
        const baseRevision = registryRevision;
        const result = await bridge.apply(ops, baseRevision);
        inFlightOps = Math.max(0, inFlightOps - 1);
        registryRevision = result.revision;
        hooks?.onCommit?.(result);
        if (inFlightOps === 0) {
          hydrateFromRegistrySnapshot(result.snapshot, {
            localDeviceId: bridge.localDeviceId,
            deviceNames: bridge.getDeviceNames?.(),
          });
          if (getState().lastRegistryError) {
            setState((current) => ({ ...current, lastRegistryError: null }));
          }
        }
      } catch (error) {
        inFlightOps = Math.max(0, inFlightOps - 1);
        if (isDaemonUpgradeRequiredError(error)) {
          registryBridge = null;
          setState((current) => ({ ...current, registryMode: "local" }));
          return;
        }
        hooks?.onRollback?.();
        const refusal = formatRegistryErrorReason(error);
        const restored = mergePrivateTabsIntoRollback(rollbackState, getState(), refusal);
        commit(restored);
        bridge.onRefusal?.(refusal);

        if (bridge.get && inFlightOps === 0) {
          try {
            const latest = await bridge.get(registryRevision);
            if (!latest.unchanged && (registryRevision === undefined || latest.revision > registryRevision)) {
              hydrateFromRegistrySnapshot(latest, {
                localDeviceId: bridge.localDeviceId,
                deviceNames: bridge.getDeviceNames?.(),
              });
              setState((current) => ({ ...current, lastRegistryError: refusal }));
            }
          } catch {
            // Keep the clean rollback state and surfaced refusal reason.
          }
        }
      }
    });
  }

  function attachRegistry(bridge: BrowserRegistryBridge): () => void {
    registryBridge = bridge;
    const prev = getState();
    const deviceNames = bridge.getDeviceNames?.();
    if (
      prev.registryMode !== "registry"
      || (bridge.localDeviceId && prev.localMachineId !== bridge.localDeviceId)
      || (deviceNames && Object.keys(deviceNames).length > 0)
    ) {
      commit({
        ...prev,
        registryMode: "registry",
        ...(bridge.localDeviceId ? { localMachineId: bridge.localDeviceId } : {}),
        ...(deviceNames && Object.keys(deviceNames).length > 0 ? { deviceNames } : {}),
      });
    }
    return () => {
      if (registryBridge === bridge) {
        registryBridge = null;
      }
    };
  }

  function remapLocalIds(maps: {
    spaceIdMap?: Readonly<Record<string, string>>;
    tabIdMap?: Readonly<Record<string, string>>;
  }): void {
    const spaceMap = maps.spaceIdMap ?? {};
    const tabMap = maps.tabIdMap ?? {};
    const mapSpace = (id: string) => spaceMap[id] ?? id;
    const mapTab = (id: string | null) => (id ? (tabMap[id] ?? id) : null);

    setState((prev) => {
      const activeBrowserIdBySpace: Record<string, string | null> = {};
      for (const [spaceId, browserId] of Object.entries(prev.activeBrowserIdBySpace)) {
        activeBrowserIdBySpace[mapSpace(spaceId)] = mapTab(browserId);
      }
      const splitSecondaryBySpace = prev.splitSecondaryBySpace
        ? Object.fromEntries(
            Object.entries(prev.splitSecondaryBySpace).map(([spaceId, browserId]) => [mapSpace(spaceId), mapTab(browserId)]),
          )
        : undefined;
      const focusedBrowserIdBySpace = prev.focusedBrowserIdBySpace
        ? Object.fromEntries(
            Object.entries(prev.focusedBrowserIdBySpace).map(([spaceId, browserId]) => [mapSpace(spaceId), mapTab(browserId)]),
          )
        : undefined;
      const splitAttachments: Record<string, BrowserSplitAttachment> = {};
      for (const [browserId, attachment] of Object.entries(prev.splitAttachments)) {
        splitAttachments[tabMap[browserId] ?? browserId] = attachment;
      }
      const remappedMeta: Record<string, PersistedLocalTabMeta> = {};
      for (const [oldId, meta] of Object.entries(restoredLocalTabMeta)) {
        remappedMeta[tabMap[oldId] ?? oldId] = meta;
      }
      for (const [oldId, tab] of Object.entries(prev.tabs)) {
        if (isTabPrivate(tab)) continue;
        const newId = tabMap[oldId] ?? oldId;
        if (!remappedMeta[newId]) {
          remappedMeta[newId] = {
            lastActiveAt: tab.lastActiveAt,
            ...(tab.worktreeTag ? { worktreeTag: tab.worktreeTag } : {}),
          };
        }
      }
      restoredLocalTabMeta = remappedMeta;
      return {
        ...prev,
        activeSpaceId: mapSpace(prev.activeSpaceId),
        activeBrowserIdBySpace,
        ...(splitSecondaryBySpace ? { splitSecondaryBySpace } : {}),
        ...(focusedBrowserIdBySpace ? { focusedBrowserIdBySpace } : {}),
        miniBrowserId: mapTab(prev.miniBrowserId),
        splitAttachments,
        mru: prev.mru.map((id) => tabMap[id] ?? id),
      };
    });
  }

  function flushRegistryOps(): Promise<void> {
    return opQueue;
  }

  function clearRegistryError(): void {
    const prev = getState();
    if (!prev.lastRegistryError) return;
    commit({ ...prev, lastRegistryError: null });
  }

  function spaceById(spaceId: string | undefined): BrowserSpace | undefined {
    return spaceId ? getState().spaces[spaceId] : undefined;
  }

  function firstFavoriteCount(): number {
    return Object.values(getState().tabs).filter((tab) => tab.section === "favorite").length;
  }

  function removeTab(tab: BrowserStoreTab): BrowserStoreState {
    const prev = getState();
    const tabs = { ...prev.tabs };
    delete tabs[tab.browserId];
    const splitAttachments = { ...prev.splitAttachments };
    delete splitAttachments[tab.browserId];
    const activeBrowserIdBySpace = { ...prev.activeBrowserIdBySpace };
    for (const [spaceId, browserId] of Object.entries(activeBrowserIdBySpace)) {
      if (browserId === tab.browserId) activeBrowserIdBySpace[spaceId] = null;
    }
    const splitSecondaryBySpace = prev.splitSecondaryBySpace ? { ...prev.splitSecondaryBySpace } : undefined;
    if (splitSecondaryBySpace) {
      for (const [spaceId, browserId] of Object.entries(splitSecondaryBySpace)) {
        if (browserId === tab.browserId) splitSecondaryBySpace[spaceId] = null;
      }
    }
    const focusedBrowserIdBySpace = prev.focusedBrowserIdBySpace ? { ...prev.focusedBrowserIdBySpace } : undefined;
    if (focusedBrowserIdBySpace) {
      for (const [spaceId, browserId] of Object.entries(focusedBrowserIdBySpace)) {
        if (browserId === tab.browserId) {
          focusedBrowserIdBySpace[spaceId] = activeBrowserIdBySpace[spaceId] ?? null;
        }
      }
    }
    return {
      ...prev,
      tabs,
      splitAttachments,
      activeBrowserIdBySpace,
      ...(splitSecondaryBySpace ? { splitSecondaryBySpace } : {}),
      ...(focusedBrowserIdBySpace ? { focusedBrowserIdBySpace } : {}),
      mru: prev.mru.filter((browserId) => browserId !== tab.browserId),
      miniBrowserId: prev.miniBrowserId === tab.browserId ? null : prev.miniBrowserId,
    };
  }

  const actions: BrowserStoreActions = {
    createSpace(input) {
      const name = input.name.trim();
      if (!name) return failure("invalid-name");
      const prev = getState();
      const ordered = sortSpaces(prev.spaces);
      const lastRank = ordered[ordered.length - 1]?.rank;
      const rank = registryBridge ? rankBetweenOpt(lastRank, null) : undefined;
      const space: BrowserSpace = {
        id: allocateSharedId("space"),
        name,
        color: input.color?.trim() || DEFAULT_SPACE_COLOR,
        icon: isSpaceIdentityIcon(input.icon) ? input.icon : undefined,
        profileId: readString(input.profileId),
        order: ordered.length,
        ...(rank ? { rank } : {}),
      };
      setState((current) => ({ ...current, spaces: { ...current.spaces, [space.id]: space } }));
      if (registryBridge && !isPrivateBrowserProfileId(space.profileId)) {
        enqueueRegistryTx(prev, [{
          op: "createSpace",
          spaceId: space.id,
          name: space.name,
          color: space.color,
          ...(space.icon ? { icon: space.icon } : {}),
          ...(space.profileId ? { profileId: space.profileId } : {}),
          ...(rank ? { rank } : {}),
        }]);
      }
      return success(space);
    },

    renameSpace(spaceId, name) {
      const prev = getState();
      const space = prev.spaces[spaceId];
      if (!space) return failure("unknown-space");
      const trimmed = name.trim();
      if (!trimmed) return failure("invalid-name");
      const next = { ...space, name: trimmed };
      setState((current) => ({ ...current, spaces: { ...current.spaces, [spaceId]: next } }));
      if (registryBridge) {
        enqueueRegistryTx(prev, [{ op: "renameSpace", spaceId, name: trimmed }]);
      }
      return success(next);
    },

    recolorSpace(spaceId, color) {
      const prev = getState();
      const space = prev.spaces[spaceId];
      if (!space) return failure("unknown-space");
      const nextColor = color.trim() || DEFAULT_SPACE_COLOR;
      const next = { ...space, color: nextColor };
      setState((current) => ({ ...current, spaces: { ...current.spaces, [spaceId]: next } }));
      if (registryBridge) {
        enqueueRegistryTx(prev, [{ op: "renameSpace", spaceId, color: nextColor }]);
      }
      return success(next);
    },

    deleteSpace(spaceId) {
      const prev = getState();
      const space = prev.spaces[spaceId];
      if (!space) return failure("unknown-space");
      const fallback = sortSpaces(prev.spaces).find((candidate) => candidate.id !== spaceId);
      if (!fallback) return failure("cannot-delete-last-space");

      const spaces = { ...prev.spaces };
      delete spaces[spaceId];
      const folders: Record<string, BrowserFolder> = {};
      for (const folder of Object.values(prev.folders)) {
        folders[folder.id] = folder.spaceId === spaceId ? { ...folder, spaceId: fallback.id } : folder;
      }
      const tabs: Record<string, BrowserStoreTab> = {};
      for (const tab of Object.values(prev.tabs)) {
        tabs[tab.browserId] = tab.spaceId === spaceId ? { ...tab, spaceId: fallback.id } : tab;
      }
      const activeBrowserIdBySpace = { ...prev.activeBrowserIdBySpace };
      delete activeBrowserIdBySpace[spaceId];
      const splitSecondaryBySpace = prev.splitSecondaryBySpace ? { ...prev.splitSecondaryBySpace } : undefined;
      if (splitSecondaryBySpace) delete splitSecondaryBySpace[spaceId];
      const focusedBrowserIdBySpace = prev.focusedBrowserIdBySpace ? { ...prev.focusedBrowserIdBySpace } : undefined;
      if (focusedBrowserIdBySpace) delete focusedBrowserIdBySpace[spaceId];
      commit({
        ...prev,
        spaces,
        folders,
        tabs,
        activeBrowserIdBySpace,
        ...(splitSecondaryBySpace ? { splitSecondaryBySpace } : {}),
        ...(focusedBrowserIdBySpace ? { focusedBrowserIdBySpace } : {}),
        activeSpaceId: prev.activeSpaceId === spaceId ? fallback.id : prev.activeSpaceId,
      });
      if (registryBridge) {
        enqueueRegistryTx(prev, [{ op: "deleteSpace", spaceId }]);
      }
      return success(space);
    },

    reorderSpaces(spaceId, toIndex) {
      const prev = getState();
      if (!prev.spaces[spaceId]) return failure("unknown-space");
      const ordered = sortSpaces(prev.spaces).filter((candidate) => candidate.id !== spaceId);
      const targetIndex = clampIndex(toIndex, ordered.length);
      const leftRank = ordered[targetIndex - 1]?.rank;
      const rightRank = ordered[targetIndex]?.rank;
      const nextRank = registryBridge ? rankBetweenOpt(leftRank, rightRank) : prev.spaces[spaceId].rank;
      ordered.splice(targetIndex, 0, {
        ...prev.spaces[spaceId],
        ...(nextRank ? { rank: nextRank } : {}),
      });
      const spaces: Record<string, BrowserSpace> = {};
      ordered.forEach((candidate, index) => {
        spaces[candidate.id] = { ...candidate, order: index };
      });
      setState((current) => ({ ...current, spaces }));
      if (registryBridge && nextRank) {
        enqueueRegistryTx(prev, [{ op: "renameSpace", spaceId, rank: nextRank }]);
      }
      return success(sortSpaces(spaces));
    },

    setActiveSpace(spaceId) {
      const space = spaceById(spaceId);
      if (!space) return failure("unknown-space");
      const reaped = reapUnprotectedRemotelyClosedTabs({ ...getState(), activeSpaceId: spaceId });
      commit(reaped.state);
      for (const item of reaped.reaped) {
        registryBridge?.onRemoteTabClosed?.(item.entry, item.liveBrowserId);
      }
      return success(space);
    },

    setSpaceIcon(spaceId, icon) {
      const prev = getState();
      const space = prev.spaces[spaceId];
      if (!space) return failure("unknown-space");
      const nextIcon = isSpaceIdentityIcon(icon) ? icon : undefined;
      const next = { ...space, icon: nextIcon };
      setState((current) => ({ ...current, spaces: { ...current.spaces, [spaceId]: next } }));
      if (registryBridge) {
        enqueueRegistryTx(prev, [{ op: "renameSpace", spaceId, icon: nextIcon ?? null }]);
      }
      return success(next);
    },

    setSuspended(browserId, suspended) {
      const prev = getState();
      const tabKey = resolveTabKeyFromState(prev, browserId);
      const tab = tabKey ? prev.tabs[tabKey] : undefined;
      if (!tab || !tabKey) return failure("unknown-tab");
      const next: BrowserStoreTab = {
        ...withoutLiveState(tab),
        suspended,
        ...(prev.registryMode === "registry" ? { state: suspended ? "asleep" : "live" } : {}),
      };
      if (prev.registryMode === "registry") {
        if (suspended) {
          delete next.liveBrowserId;
        } else {
          next.liveBrowserId = tab.liveBrowserId ?? tabKey;
          next.instanceOwner = tab.instanceOwner ?? "desktop";
        }
      }
      const activeBrowserIdBySpace = { ...prev.activeBrowserIdBySpace };
      const splitSecondaryBySpace = prev.splitSecondaryBySpace ? { ...prev.splitSecondaryBySpace } : undefined;
      const focusedBrowserIdBySpace = prev.focusedBrowserIdBySpace ? { ...prev.focusedBrowserIdBySpace } : undefined;
      if (suspended) {
        for (const spaceId of Object.keys(activeBrowserIdBySpace)) {
          if (activeBrowserIdBySpace[spaceId] === tabKey) activeBrowserIdBySpace[spaceId] = null;
        }
        if (splitSecondaryBySpace) {
          for (const spaceId of Object.keys(splitSecondaryBySpace)) {
            if (splitSecondaryBySpace[spaceId] === tabKey) splitSecondaryBySpace[spaceId] = null;
          }
        }
        if (focusedBrowserIdBySpace) {
          for (const spaceId of Object.keys(focusedBrowserIdBySpace)) {
            if (focusedBrowserIdBySpace[spaceId] === tabKey) {
              focusedBrowserIdBySpace[spaceId] = activeBrowserIdBySpace[spaceId] ?? null;
            }
          }
        }
      }
      commit({
        ...prev,
        tabs: { ...prev.tabs, [tabKey]: next },
        activeBrowserIdBySpace,
        ...(splitSecondaryBySpace ? { splitSecondaryBySpace } : {}),
        ...(focusedBrowserIdBySpace ? { focusedBrowserIdBySpace } : {}),
      });
      if (registryBridge && suspended && syncedTabIds.has(tabKey) && !isTabPrivate(tab)) {
        enqueueRegistryTx(prev, [{ op: "removeInstance", tabId: tabKey }]);
      } else if (registryBridge && !suspended && syncedTabIds.has(tabKey) && !isTabPrivate(tab)) {
        enqueueRegistryTx(prev, [{
          op: "upsertInstance",
          tabId: tabKey,
          browserId: next.liveBrowserId ?? tabKey,
          owner: next.instanceOwner ?? "desktop",
          state: "live",
          isAgentTab: false,
          ...(next.profileId ? { profileId: next.profileId } : {}),
          url: next.url,
          title: next.title,
        }]);
      }
      return success(next);
    },

    upsertTab(input) {
      const prev = getState();
      const rawBrowserId = input.browserId?.trim();
      if (!rawBrowserId) return failure("unknown-tab");
      const resolvedKey = resolveTabKeyFromState(prev, rawBrowserId) ?? rawBrowserId;
      const existing = prev.tabs[resolvedKey];
      const spaceId = input.spaceId ?? existing?.spaceId ?? prev.activeSpaceId;
      if (!prev.spaces[spaceId]) return failure("unknown-space");
      const section = input.section ?? existing?.section ?? "today";
      let folderId = input.folderId === null ? undefined : input.folderId ?? existing?.folderId;
      if (section !== "pinned") folderId = undefined;
      if (folderId) {
        const folder = prev.folders[folderId];
        if (!folder || folder.spaceId !== spaceId) return failure("unknown-folder");
      }
      if (section === "favorite" && existing?.section !== "favorite" && firstFavoriteCount() >= MAX_FAVORITES) {
        return failure("favorite-limit");
      }

      const groupSiblings = tabsInGroup(prev, spaceId, section, folderId);
      const nextRank = existing?.rank ?? (
        registryBridge
          ? rankBetweenOpt(groupSiblings[groupSiblings.length - 1]?.rank, null)
          : undefined
      );
      const resolvedPrivate = input.private ?? existing?.private ?? isPrivateBrowserProfileId(input.profileId ?? prev.spaces[spaceId].profileId);
      const tab: BrowserStoreTab = {
        browserId: resolvedKey,
        ...(prev.registryMode === "registry" && !resolvedPrivate ? { tabId: existing?.tabId ?? resolvedKey } : {}),
        ...(existing?.liveBrowserId ? { liveBrowserId: existing.liveBrowserId } : {}),
        ...(existing?.state ? { state: existing.state } : prev.registryMode === "registry" ? { state: input.suspended ? "asleep" : "live" } : {}),
        ...(existing?.instanceOwner ? { instanceOwner: existing.instanceOwner } : {}),
        spaceId,
        section,
        url: input.url ?? existing?.url ?? "about:blank",
        title: input.title === null ? "" : input.title ?? existing?.title ?? "",
        order: input.order ?? existing?.order ?? groupSiblings.length,
        ...(nextRank ? { rank: nextRank } : {}),
        ...(existing?.originMachineId ? { originMachineId: existing.originMachineId } : {}),
        ...(existing?.originWorkspaceKey ? { originWorkspaceKey: existing.originWorkspaceKey } : {}),
        ...(existing?.pageState ? { pageState: existing.pageState } : {}),
        lastActiveAt: input.lastActiveAt ?? existing?.lastActiveAt ?? now(),
        private: resolvedPrivate,
        agentControlled: input.agentControlled ?? existing?.agentControlled ?? false,
        suspended: input.suspended ?? existing?.suspended ?? false,
        profileId: input.profileId ?? existing?.profileId ?? prev.spaces[spaceId].profileId,
      };
      const faviconUrl = input.faviconUrl === null ? undefined : input.faviconUrl ?? existing?.faviconUrl;
      if (faviconUrl) tab.faviconUrl = faviconUrl;
      if (folderId) tab.folderId = folderId;
      const worktreeTag = input.worktreeTag === null ? undefined : input.worktreeTag ?? existing?.worktreeTag;
      if (worktreeTag) tab.worktreeTag = worktreeTag;
      const engine = input.engine ?? existing?.engine;
      if (engine) tab.engine = engine;
      // Live host state is not an input: an upsert of an existing tab keeps what the session reported.
      if (existing && typeof existing.loading === "boolean") tab.loading = existing.loading;
      if (existing && typeof existing.canGoBack === "boolean") tab.canGoBack = existing.canGoBack;
      if (existing && typeof existing.canGoForward === "boolean") tab.canGoForward = existing.canGoForward;
      if (existing?.hydrationError) tab.hydrationError = existing.hydrationError;
      if (existing?.remotelyClosed) tab.remotelyClosed = existing.remotelyClosed;
      if (existing && typeof existing.playingMedia === "boolean") tab.playingMedia = existing.playingMedia;
      if (existing && typeof existing.hasUnsavedInput === "boolean" && tab.url === existing.url) {
        tab.hasUnsavedInput = existing.hasUnsavedInput;
      }
      if (existing?.pendingRemoteNavigation && tab.url !== existing.pendingRemoteNavigation.url) {
        tab.pendingRemoteNavigation = existing.pendingRemoteNavigation;
      }
      if (existing?.dismissedRemoteNavigationUrl && tab.url !== existing.dismissedRemoteNavigationUrl) {
        tab.dismissedRemoteNavigationUrl = existing.dismissedRemoteNavigationUrl;
      }

      setState((current) => ({ ...current, tabs: { ...current.tabs, [resolvedKey]: tab } }));

      if (registryBridge && !isTabPrivate(tab) && isSyncableSharedTabUrl(tab.url)) {
        const safeFavicon = tab.faviconUrl && isSafeFaviconUrl(tab.faviconUrl) ? tab.faviconUrl : undefined;
        if (!syncedTabIds.has(resolvedKey)) {
          syncedTabIds.add(resolvedKey);
          enqueueRegistryTx(
            prev,
            [{
              op: "openTab",
              tabId: resolvedKey,
              spaceId: tab.spaceId,
              ...(tab.profileId ? { profileId: tab.profileId } : {}),
              section: tab.section,
              ...(tab.folderId ? { folderId: tab.folderId } : {}),
              ...(tab.rank ? { rank: tab.rank } : {}),
              url: tab.url,
              title: tab.title,
              ...(safeFavicon ? { faviconUrl: safeFavicon } : {}),
              ...(tab.engine ? { engineHint: tab.engine } : {}),
              ...(registryBridge.localDeviceId ? { originMachineId: registryBridge.localDeviceId } : {}),
              ...(tab.worktreeTag ? { originWorkspaceKey: tab.worktreeTag.workspaceId } : {}),
              isPrivate: false,
            }],
            { onRollback: () => syncedTabIds.delete(resolvedKey) },
          );
        } else if (existing) {
          const ops: BrowserRegistryOp[] = [];
          const contentChanged = tab.url !== existing.url
            || tab.title !== existing.title
            || tab.faviconUrl !== existing.faviconUrl
            || tab.engine !== existing.engine;
          if (contentChanged) {
            ops.push({
              op: "navigateTab",
              tabId: resolvedKey,
              url: tab.url,
              title: tab.title,
              ...(tab.faviconUrl !== existing.faviconUrl
                ? { faviconUrl: safeFavicon ?? null }
                : {}),
              ...(tab.engine !== existing.engine
                ? { engineHint: tab.engine ?? null }
                : {}),
            });
          }
          const placementChanged = tab.spaceId !== existing.spaceId
            || tab.profileId !== existing.profileId
            || tab.section !== existing.section
            || tab.folderId !== existing.folderId;
          if (placementChanged) {
            ops.push({
              op: "moveTab",
              tabId: resolvedKey,
              spaceId: tab.spaceId,
              ...(tab.profileId ? { profileId: tab.profileId } : {}),
              section: tab.section,
              folderId: tab.folderId ?? null,
              ...(tab.rank ? { rank: tab.rank } : {}),
            });
          }
          if (ops.length > 0) {
            enqueueRegistryTx(prev, ops);
          }
        }
      }

      return success(tab);
    },

    closeTab(browserId, options) {
      const prev = getState();
      const tabKey = resolveTabKeyFromState(prev, browserId);
      const tab = tabKey ? prev.tabs[tabKey] : undefined;
      if (!tab || !tabKey) return failure("unknown-tab");
      const reason = options?.reason ?? "closed";
      const next = removeTab(tab);
      const archived = !tab.private && !(reason === "host-closed" && prev.miniBrowserId === tabKey);
      commit({
        ...next,
        // An archived tab is not a live session: its runtime fields describe a webview that no
        // longer exists, so restoring it must not resurrect a stale loading or error state.
        archive: archived
          ? [{ tab: withoutLiveState(tab), archivedAt: now(), reason }, ...next.archive]
          : next.archive,
      });
      if (registryBridge && !isTabPrivate(tab) && syncedTabIds.has(tabKey)) {
        locallyClosedTabIds.add(tabKey);
        enqueueRegistryTx(
          prev,
          [{ op: "closeTab", tabId: tabKey }],
          {
            onCommit: () => {
              syncedTabIds.delete(tabKey);
            },
            onRollback: () => {
              locallyClosedTabIds.delete(tabKey);
            },
          },
        );
      }
      return success({ tab, archived });
    },

    closeTabsBatch(browserIds, options) {
      if (browserIds.length === 0) return { closedIds: [], archivedCount: 0 };
      const prev = getState();
      const reason = options?.reason ?? "closed";
      const resolved: Array<{ tabKey: string; tab: BrowserStoreTab }> = [];
      const removedIds = new Set<string>();
      for (const browserId of browserIds) {
        const tabKey = resolveTabKeyFromState(prev, browserId);
        if (!tabKey || removedIds.has(tabKey)) continue;
        const tab = prev.tabs[tabKey];
        if (!tab) continue;
        removedIds.add(tabKey);
        resolved.push({ tabKey, tab });
      }
      if (resolved.length === 0) return { closedIds: [], archivedCount: 0 };

      const stamp = now();
      const tabs: Record<string, BrowserStoreTab> = {};
      for (const tab of Object.values(prev.tabs)) {
        if (!removedIds.has(tab.browserId)) tabs[tab.browserId] = tab;
      }
      const splitAttachments: Record<string, BrowserSplitAttachment> = {};
      for (const [browserId, attachment] of Object.entries(prev.splitAttachments)) {
        if (!removedIds.has(browserId)) splitAttachments[browserId] = attachment;
      }
      const activeBrowserIdBySpace: Record<string, string | null> = {};
      for (const [spaceId, browserId] of Object.entries(prev.activeBrowserIdBySpace)) {
        activeBrowserIdBySpace[spaceId] = browserId && removedIds.has(browserId) ? null : browserId;
      }
      const splitSecondaryBySpace = prev.splitSecondaryBySpace ? { ...prev.splitSecondaryBySpace } : undefined;
      if (splitSecondaryBySpace) {
        for (const [spaceId, browserId] of Object.entries(splitSecondaryBySpace)) {
          if (browserId && removedIds.has(browserId)) splitSecondaryBySpace[spaceId] = null;
        }
      }
      const focusedBrowserIdBySpace = prev.focusedBrowserIdBySpace ? { ...prev.focusedBrowserIdBySpace } : undefined;
      if (focusedBrowserIdBySpace) {
        for (const [spaceId, browserId] of Object.entries(focusedBrowserIdBySpace)) {
          if (browserId && removedIds.has(browserId)) {
            focusedBrowserIdBySpace[spaceId] = activeBrowserIdBySpace[spaceId] ?? null;
          }
        }
      }
      // Prepend in reverse order so archive[0] is the last-closed tab, matching sequential closeTab calls.
      const archivedEntries: BrowserArchiveEntry[] = [];
      for (let i = resolved.length - 1; i >= 0; i -= 1) {
        const { tabKey, tab } = resolved[i];
        const archived = !tab.private && !(reason === "host-closed" && prev.miniBrowserId === tabKey);
        if (archived) {
          archivedEntries.push({ tab: withoutLiveState(tab), archivedAt: stamp, reason });
        }
      }
      commit({
        ...prev,
        tabs,
        splitAttachments,
        activeBrowserIdBySpace,
        ...(splitSecondaryBySpace ? { splitSecondaryBySpace } : {}),
        ...(focusedBrowserIdBySpace ? { focusedBrowserIdBySpace } : {}),
        mru: prev.mru.filter((browserId) => !removedIds.has(browserId)),
        miniBrowserId: prev.miniBrowserId && removedIds.has(prev.miniBrowserId) ? null : prev.miniBrowserId,
        archive: archivedEntries.length > 0 ? [...archivedEntries, ...prev.archive] : prev.archive,
      });
      if (registryBridge) {
        const closeIds = resolved
          .filter(({ tabKey, tab }) => !isTabPrivate(tab) && syncedTabIds.has(tabKey))
          .map(({ tabKey }) => tabKey);
        if (closeIds.length > 0) {
          for (const id of closeIds) locallyClosedTabIds.add(id);
          enqueueRegistryTx(
            prev,
            closeIds.map((tabId) => ({ op: "closeTab" as const, tabId })),
            {
              onCommit: () => {
                for (const id of closeIds) syncedTabIds.delete(id);
              },
              onRollback: () => {
                for (const id of closeIds) locallyClosedTabIds.delete(id);
              },
            },
          );
        }
      }
      return {
        closedIds: resolved.map(({ tabKey }) => tabKey),
        archivedCount: archivedEntries.length,
      };
    },

    moveTab(browserId, target) {
      const prev = getState();
      const tabKey = resolveTabKeyFromState(prev, browserId);
      const tab = tabKey ? prev.tabs[tabKey] : undefined;
      if (!tab || !tabKey) return failure("unknown-tab");
      const spaceId = target.spaceId ?? tab.spaceId;
      if (!prev.spaces[spaceId]) return failure("unknown-space");
      const section = target.section ?? tab.section;
      const sameGroup = spaceId === tab.spaceId && section === tab.section;
      let folderId = target.folderId === null ? undefined : target.folderId ?? (sameGroup ? tab.folderId : undefined);
      if (section !== "pinned") folderId = undefined;
      if (folderId) {
        const folder = prev.folders[folderId];
        if (!folder || folder.spaceId !== spaceId) return failure("unknown-folder");
      }
      if (section === "favorite" && tab.section !== "favorite" && firstFavoriteCount() >= MAX_FAVORITES) {
        return failure("favorite-limit");
      }

      const moved: BrowserStoreTab = { ...tab, spaceId, section };
      if (folderId) moved.folderId = folderId;
      else delete moved.folderId;
      const sourceKey = groupKey(tab.spaceId, tab.section, tab.folderId);
      const targetKey = groupKey(spaceId, section, folderId);

      // Build the target list (without the moved tab), seat it at the requested slot, renumber.
      const tabs = { ...prev.tabs };
      const targetOrder = sortTabs(
        Object.values(tabs).filter((candidate) => groupOf(candidate) === targetKey && candidate.browserId !== tabKey),
      );
      const targetIndex = clampIndex(target.index ?? targetOrder.length, targetOrder.length);
      const leftRank = targetOrder[targetIndex - 1]?.rank;
      const rightRank = targetOrder[targetIndex]?.rank;
      const nextRank = registryBridge ? rankBetweenOpt(leftRank, rightRank) : moved.rank;
      if (nextRank) moved.rank = nextRank;

      targetOrder.splice(targetIndex, 0, moved);
      targetOrder.forEach((candidate, index) => {
        tabs[candidate.browserId] = { ...candidate, order: index };
      });
      if (sourceKey !== targetKey) {
        const sourceOrder = sortTabs(Object.values(tabs).filter((candidate) => groupOf(candidate) === sourceKey));
        sourceOrder.forEach((candidate, index) => {
          tabs[candidate.browserId] = { ...candidate, order: index };
        });
      }
      let splitSecondaryBySpace = prev.splitSecondaryBySpace;
      let focusedBrowserIdBySpace = prev.focusedBrowserIdBySpace;
      let activeBrowserIdBySpace = prev.activeBrowserIdBySpace;
      if (spaceId !== tab.spaceId) {
        if (activeBrowserIdBySpace[tab.spaceId] === tabKey) {
          // The Space it leaves shows its other split pane, or picks its next tab.
          activeBrowserIdBySpace = { ...activeBrowserIdBySpace, [tab.spaceId]: selectSplitSecondaryId(prev, tab.spaceId) };
          splitSecondaryBySpace = { ...splitSecondaryBySpace, [tab.spaceId]: null };
        } else if (splitSecondaryBySpace?.[tab.spaceId] === tabKey) {
          splitSecondaryBySpace = { ...splitSecondaryBySpace, [tab.spaceId]: null };
        }
        if (focusedBrowserIdBySpace?.[tab.spaceId] === tabKey) {
          focusedBrowserIdBySpace = {
            ...focusedBrowserIdBySpace,
            [tab.spaceId]: activeBrowserIdBySpace[tab.spaceId] ?? null,
          };
        }
      }
      commit({
        ...prev,
        tabs,
        activeBrowserIdBySpace,
        ...(splitSecondaryBySpace !== prev.splitSecondaryBySpace ? { splitSecondaryBySpace } : {}),
        ...(focusedBrowserIdBySpace !== prev.focusedBrowserIdBySpace ? { focusedBrowserIdBySpace } : {}),
      });
      if (registryBridge && !isTabPrivate(tab) && syncedTabIds.has(tabKey)) {
        enqueueRegistryTx(prev, [{
          op: "moveTab",
          tabId: tabKey,
          spaceId,
          ...(tab.profileId ? { profileId: tab.profileId } : {}),
          section,
          folderId: folderId ?? null,
          ...(nextRank ? { rank: nextRank } : {}),
        }]);
      }
      return success(tabs[tabKey]);
    },

    tidyTabsBatch(spaceId, groups) {
      const prev = getState();
      if (!prev.spaces[spaceId] || groups.length === 0) {
        return { foldersCreated: [], moved: [] };
      }

      const folders: Record<string, BrowserFolder> = { ...prev.folders };
      const tabs: Record<string, BrowserStoreTab> = { ...prev.tabs };
      const ops: BrowserRegistryOp[] = [];
      const foldersCreated: BrowserFolder[] = [];
      const moved: Array<{ browserId: string; folderId: string }> = [];

      // Index existing folders in `spaceId` by lowercased trimmed name (preserving sorted order).
      const sortedSpaceFolders = sortFolders(prev.folders).filter((f) => f.spaceId === spaceId);
      const folderByName = new Map<string, BrowserFolder>();
      for (const folder of sortedSpaceFolders) {
        const key = folder.name.trim().toLowerCase();
        if (!folderByName.has(key)) folderByName.set(key, folder);
      }
      const rootSiblings = sortedSpaceFolders.filter((f) => f.parentId === undefined);
      let nextFolderOrder = rootSiblings.length;
      let lastFolderRank = rootSiblings[rootSiblings.length - 1]?.rank;

      // Track existing pinned tabs per folderId in one O(T) pass so each moved tab gets O(1) order & rank.
      const folderTabsMap = new Map<string, BrowserStoreTab[]>();
      for (const tab of Object.values(prev.tabs)) {
        if (tab.spaceId === spaceId && tab.section === "pinned" && tab.folderId) {
          const bucket = folderTabsMap.get(tab.folderId);
          if (bucket) bucket.push(tab);
          else folderTabsMap.set(tab.folderId, [tab]);
        }
      }
      for (const bucket of folderTabsMap.values()) {
        bucket.sort((a, b) => a.order - b.order || a.browserId.localeCompare(b.browserId));
      }

      const movedTabKeys = new Set<string>();
      for (const group of groups) {
        const trimmedName = group.domain.trim();
        if (!trimmedName || group.browserIds.length === 0) continue;
        const nameKey = trimmedName.toLowerCase();
        let folder = folderByName.get(nameKey);
        if (!folder) {
          const rank = registryBridge ? rankBetweenOpt(lastFolderRank, null) : undefined;
          if (rank) lastFolderRank = rank;
          folder = {
            id: allocateSharedId("folder"),
            spaceId,
            name: trimmedName,
            order: nextFolderOrder,
            ...(rank ? { rank } : {}),
          };
          nextFolderOrder += 1;
          folders[folder.id] = folder;
          folderByName.set(nameKey, folder);
          foldersCreated.push(folder);
          if (registryBridge) {
            ops.push({
              op: "createFolder",
              folderId: folder.id,
              spaceId,
              name: trimmedName,
              ...(rank ? { rank } : {}),
            });
          }
        }

        let targetBucket = folderTabsMap.get(folder.id);
        if (!targetBucket) {
          targetBucket = [];
          folderTabsMap.set(folder.id, targetBucket);
        }

        for (const browserId of group.browserIds) {
          const tabKey = resolveTabKeyFromState(prev, browserId);
          if (!tabKey || movedTabKeys.has(tabKey)) continue;
          const tab = tabs[tabKey];
          if (!tab || tab.spaceId !== spaceId) continue;
          movedTabKeys.add(tabKey);

          const leftRank = targetBucket[targetBucket.length - 1]?.rank;
          const nextRank = registryBridge ? rankBetweenOpt(leftRank, null) : tab.rank;
          const updated: BrowserStoreTab = {
            ...tab,
            spaceId,
            section: "pinned",
            folderId: folder.id,
            order: targetBucket.length,
            ...(nextRank ? { rank: nextRank } : {}),
          };
          tabs[tabKey] = updated;
          targetBucket.push(updated);
          moved.push({ browserId: tabKey, folderId: folder.id });

          if (registryBridge && !isTabPrivate(tab) && syncedTabIds.has(tabKey)) {
            ops.push({
              op: "moveTab",
              tabId: tabKey,
              spaceId,
              ...(tab.profileId ? { profileId: tab.profileId } : {}),
              section: "pinned",
              folderId: folder.id,
              ...(nextRank ? { rank: nextRank } : {}),
            });
          }
        }
      }

      if (foldersCreated.length === 0 && moved.length === 0) {
        return { foldersCreated: [], moved: [] };
      }

      // Renumber remaining Today tabs in `spaceId` once.
      const remainingToday = sortTabs(
        Object.values(tabs).filter(
          (candidate) => candidate.spaceId === spaceId && candidate.section === "today" && !candidate.folderId,
        ),
      );
      remainingToday.forEach((candidate, index) => {
        if (candidate.order !== index) {
          tabs[candidate.browserId] = { ...candidate, order: index };
        }
      });

      commit({ ...prev, folders, tabs });
      if (registryBridge && ops.length > 0) {
        enqueueRegistryTx(prev, ops);
      }
      return { foldersCreated, moved };
    },

    createFolder(input) {
      const prev = getState();
      const spaceId = input.spaceId ?? prev.activeSpaceId;
      if (!prev.spaces[spaceId]) return failure("unknown-space");
      const name = input.name.trim();
      if (!name) return failure("invalid-name");
      const parentId = input.parentId ?? undefined;
      if (parentId) {
        const parent = prev.folders[parentId];
        if (!parent || parent.spaceId !== spaceId) return failure("unknown-folder");
      }
      const siblings = sortFolders(prev.folders).filter((candidate) => candidate.spaceId === spaceId && candidate.parentId === parentId);
      const rank = registryBridge ? rankBetweenOpt(siblings[siblings.length - 1]?.rank, null) : undefined;
      const folder: BrowserFolder = {
        id: allocateSharedId("folder"),
        spaceId,
        name,
        order: siblings.length,
        ...(rank ? { rank } : {}),
      };
      if (parentId) folder.parentId = parentId;
      setState((current) => ({ ...current, folders: { ...current.folders, [folder.id]: folder } }));
      if (registryBridge) {
        enqueueRegistryTx(prev, [{
          op: "createFolder",
          folderId: folder.id,
          spaceId,
          name,
          ...(parentId ? { parentId } : {}),
          ...(rank ? { rank } : {}),
        }]);
      }
      return success(folder);
    },

    renameFolder(folderId, name) {
      const prev = getState();
      const folder = prev.folders[folderId];
      if (!folder) return failure("unknown-folder");
      const trimmed = name.trim();
      if (!trimmed) return failure("invalid-name");
      const next = { ...folder, name: trimmed };
      setState((current) => ({ ...current, folders: { ...current.folders, [folderId]: next } }));
      if (registryBridge) {
        enqueueRegistryTx(prev, [{ op: "renameFolder", folderId, name: trimmed }]);
      }
      return success(next);
    },

    deleteFolder(folderId) {
      const prev = getState();
      const folder = prev.folders[folderId];
      if (!folder) return failure("unknown-folder");
      const ops: BrowserRegistryOp[] = [];
      const folders: Record<string, BrowserFolder> = {};
      for (const candidate of Object.values(prev.folders)) {
        if (candidate.id === folderId) continue;
        if (candidate.parentId === folderId) {
          folders[candidate.id] = { ...candidate, parentId: folder.parentId };
          if (registryBridge) {
            ops.push({ op: "renameFolder", folderId: candidate.id, parentId: folder.parentId ?? null });
          }
        } else {
          folders[candidate.id] = candidate;
        }
      }
      for (const candidate of Object.values(folders)) {
        if (candidate.parentId && !folders[candidate.parentId]) delete folders[candidate.id].parentId;
      }
      const tabs: Record<string, BrowserStoreTab> = {};
      for (const tab of Object.values(prev.tabs)) {
        if (tab.folderId !== folderId) {
          tabs[tab.browserId] = tab;
          continue;
        }
        const next: BrowserStoreTab = { ...tab };
        if (folder.parentId) next.folderId = folder.parentId;
        else delete next.folderId;
        tabs[tab.browserId] = next;
        if (registryBridge && !isTabPrivate(tab) && syncedTabIds.has(tab.browserId)) {
          ops.push({ op: "moveTab", tabId: tab.browserId, folderId: folder.parentId ?? null });
        }
      }
      commit({ ...prev, folders, tabs });
      if (registryBridge) {
        ops.push({ op: "deleteFolder", folderId });
        enqueueRegistryTx(prev, ops);
      }
      return success(folder);
    },

    createProfile(input) {
      const name = input.name.trim();
      if (!name) return failure("invalid-name");
      if (input.id && isPrivateBrowserProfileId(input.id)) return failure("protected-record");
      const prev = getState();
      const existingProfiles: Record<string, BrowserSharedProfile> = prev.profiles
        ? { ...prev.profiles }
        : { [DEFAULT_PROFILE_ID]: { id: DEFAULT_PROFILE_ID, name: DEFAULT_PROFILE_NAME, order: 0, rank: "" } };
      const ordered = sortProfiles(existingProfiles);
      const lastRank = ordered[ordered.length - 1]?.rank;
      const rank = lastRank ? rankAfter(lastRank) : rankInitial();
      const id = input.id && input.id !== DEFAULT_PROFILE_ID ? input.id : allocateSharedId("profile");
      const dirId = sanitizeSafeDirId(input.dirId ?? id);
      const profile: BrowserSharedProfile = {
        id,
        name: name.slice(0, 80),
        ...(input.color ? { color: input.color } : {}),
        ...(input.icon ? { icon: input.icon } : {}),
        order: ordered.length,
        rank,
      };
      const profileDirs = { ...(prev.profileDirs ?? {}), [id]: dirId };
      commit({
        ...prev,
        profiles: { ...existingProfiles, [id]: profile },
        profileDirs,
      });
      if (registryBridge) {
        enqueueRegistryTx(prev, [
          {
            op: "createProfile",
            profileId: id,
            name: profile.name,
            ...(profile.color ? { color: profile.color } : {}),
            ...(profile.icon ? { icon: profile.icon } : {}),
            rank,
          },
          { op: "setProfileDir", profileId: id, dirId },
        ]);
      }
      return success(profile);
    },

    renameProfile(profileId, name) {
      if (isPrivateBrowserProfileId(profileId)) return failure("protected-record");
      const prev = getState();
      const existing = prev.profiles?.[profileId];
      if (!existing) return failure("unknown-profile");
      const trimmed = name.trim();
      if (!trimmed) return failure("invalid-name");
      const next: BrowserSharedProfile = { ...existing, name: trimmed.slice(0, 80) };
      commit({
        ...prev,
        profiles: { ...(prev.profiles ?? {}), [profileId]: next },
      });
      if (registryBridge) {
        enqueueRegistryTx(prev, [{ op: "renameProfile", profileId, name: next.name }]);
      }
      return success(next);
    },

    deleteProfile(profileId) {
      if (profileId === DEFAULT_PROFILE_ID || isPrivateBrowserProfileId(profileId)) {
        return failure("protected-record");
      }
      const prev = getState();
      const existing = prev.profiles?.[profileId];
      if (!existing) return failure("unknown-profile");
      const profiles = { ...(prev.profiles ?? {}) };
      delete profiles[profileId];
      const spaces: Record<string, BrowserSpace> = {};
      for (const space of Object.values(prev.spaces)) {
        spaces[space.id] = space.profileId === profileId ? { ...space, profileId: DEFAULT_PROFILE_ID } : space;
      }
      const tabs: Record<string, BrowserStoreTab> = {};
      for (const tab of Object.values(prev.tabs)) {
        tabs[tab.browserId] = tab.profileId === profileId ? { ...tab, profileId: DEFAULT_PROFILE_ID } : tab;
      }
      commit({ ...prev, profiles, spaces, tabs });
      if (registryBridge) {
        enqueueRegistryTx(prev, [{ op: "deleteProfile", profileId }]);
      }
      return success(existing);
    },

    clearToday(spaceId) {
      const prev = getState();
      const targetSpaceId = spaceId ?? prev.activeSpaceId;
      const doomed = tabsInGroup(prev, targetSpaceId, "today", undefined);
      if (doomed.length === 0) return 0;
      const stamp = now();
      const removedIds = new Set(doomed.map((tab) => tab.browserId));
      const tabs: Record<string, BrowserStoreTab> = {};
      for (const tab of Object.values(prev.tabs)) {
        if (!removedIds.has(tab.browserId)) tabs[tab.browserId] = tab;
      }
      const splitAttachments: Record<string, BrowserSplitAttachment> = {};
      for (const [browserId, attachment] of Object.entries(prev.splitAttachments)) {
        if (!removedIds.has(browserId)) splitAttachments[browserId] = attachment;
      }
      const activeBrowserIdBySpace: Record<string, string | null> = {};
      for (const [candidateSpaceId, browserId] of Object.entries(prev.activeBrowserIdBySpace)) {
        activeBrowserIdBySpace[candidateSpaceId] = browserId && removedIds.has(browserId) ? null : browserId;
      }
      const splitSecondaryBySpace = prev.splitSecondaryBySpace ? { ...prev.splitSecondaryBySpace } : undefined;
      if (splitSecondaryBySpace) {
        for (const [candidateSpaceId, browserId] of Object.entries(splitSecondaryBySpace)) {
          if (browserId && removedIds.has(browserId)) splitSecondaryBySpace[candidateSpaceId] = null;
        }
      }
      const focusedBrowserIdBySpace = prev.focusedBrowserIdBySpace ? { ...prev.focusedBrowserIdBySpace } : undefined;
      if (focusedBrowserIdBySpace) {
        for (const [candidateSpaceId, browserId] of Object.entries(focusedBrowserIdBySpace)) {
          if (browserId && removedIds.has(browserId)) {
            focusedBrowserIdBySpace[candidateSpaceId] = activeBrowserIdBySpace[candidateSpaceId] ?? null;
          }
        }
      }
      commit({
        ...prev,
        tabs,
        splitAttachments,
        activeBrowserIdBySpace,
        ...(splitSecondaryBySpace ? { splitSecondaryBySpace } : {}),
        ...(focusedBrowserIdBySpace ? { focusedBrowserIdBySpace } : {}),
        mru: prev.mru.filter((browserId) => !removedIds.has(browserId)),
        miniBrowserId: prev.miniBrowserId && removedIds.has(prev.miniBrowserId) ? null : prev.miniBrowserId,
        archive: [
          ...doomed
            .filter((tab) => !isTabPrivate(tab))
            .map((tab) => ({ tab: withoutLiveState(tab), archivedAt: stamp, reason: "cleared" as const })),
          ...prev.archive,
        ],
      });
      if (registryBridge) {
        const closeIds = doomed
          .filter((tab) => !isTabPrivate(tab) && syncedTabIds.has(tab.browserId))
          .map((tab) => tab.browserId);
        if (closeIds.length > 0) {
          for (const id of closeIds) locallyClosedTabIds.add(id);
          enqueueRegistryTx(
            prev,
            closeIds.map((tabId) => ({ op: "closeTab" as const, tabId })),
            {
              onCommit: () => {
                for (const id of closeIds) syncedTabIds.delete(id);
              },
              onRollback: () => {
                for (const id of closeIds) locallyClosedTabIds.delete(id);
              },
            },
          );
        }
      }
      return doomed.length;
    },

    restoreFromArchive(browserId) {
      const prev = getState();
      const entryIndex = prev.archive.findIndex((entry) => entry.tab.browserId === browserId);
      if (entryIndex < 0) return failure("unknown-archive-entry");
      const entry = prev.archive[entryIndex];
      const spaceId = prev.spaces[entry.tab.spaceId] ? entry.tab.spaceId : prev.activeSpaceId;
      const archive = prev.archive.filter((_, index) => index !== entryIndex);
      const todayTabs = tabsInGroup(prev, spaceId, "today", undefined);
      // In registry mode, closing a tab is final for its old `tabId`: reopening creates a new `tabId`.
      const reopenAsNewId = registryBridge !== null && !isTabPrivate(entry.tab) && isSyncableSharedTabUrl(entry.tab.url);
      const restoredId = reopenAsNewId ? allocateSharedId("tab") : browserId;
      const rank = reopenAsNewId ? rankBetweenOpt(todayTabs[todayTabs.length - 1]?.rank, null) : undefined;
      const restored: BrowserStoreTab = {
        ...entry.tab,
        browserId: restoredId,
        ...(reopenAsNewId ? { tabId: restoredId, state: "asleep", suspended: true } : {}),
        spaceId,
        section: "today",
        order: todayTabs.length,
        ...(rank ? { rank } : {}),
        lastActiveAt: now(),
      };
      delete restored.folderId;
      if (reopenAsNewId) delete restored.liveBrowserId;
      commit({
        ...prev,
        archive,
        tabs: { ...prev.tabs, [restoredId]: restored },
        mru: [restoredId, ...prev.mru.filter((id) => id !== restoredId)].slice(0, MAX_MRU_ENTRIES),
        activeBrowserIdBySpace: { ...prev.activeBrowserIdBySpace, [spaceId]: restoredId },
      });
      if (reopenAsNewId && registryBridge) {
        const safeFavicon = restored.faviconUrl && isSafeFaviconUrl(restored.faviconUrl) ? restored.faviconUrl : undefined;
        syncedTabIds.add(restoredId);
        enqueueRegistryTx(
          prev,
          [{
            op: "openTab",
            tabId: restoredId,
            spaceId,
            ...(restored.profileId ? { profileId: restored.profileId } : {}),
            section: "today",
            ...(rank ? { rank } : {}),
            url: restored.url,
            title: restored.title,
            ...(safeFavicon ? { faviconUrl: safeFavicon } : {}),
            ...(restored.engine ? { engineHint: restored.engine } : {}),
            ...(registryBridge.localDeviceId ? { originMachineId: registryBridge.localDeviceId } : {}),
            isPrivate: false,
          }],
          { onRollback: () => syncedTabIds.delete(restoredId) },
        );
      }
      return success(restored);
    },

    restoreFromArchiveBatch(browserIds) {
      if (browserIds.length === 0) return [];
      const prev = getState();
      const indexByBrowserId = new Map<string, number>();
      for (let i = 0; i < prev.archive.length; i += 1) {
        const id = prev.archive[i].tab.browserId;
        if (!indexByBrowserId.has(id)) indexByBrowserId.set(id, i);
      }

      const matchedIndices = new Set<number>();
      const entriesToRestore: BrowserArchiveEntry[] = [];
      for (const browserId of browserIds) {
        const idx = indexByBrowserId.get(browserId);
        if (idx === undefined || matchedIndices.has(idx)) continue;
        matchedIndices.add(idx);
        entriesToRestore.push(prev.archive[idx]);
      }
      if (entriesToRestore.length === 0) return [];

      const stamp = now();
      const tabs: Record<string, BrowserStoreTab> = { ...prev.tabs };
      const activeBrowserIdBySpace: Record<string, string | null> = { ...prev.activeBrowserIdBySpace };
      const todayMetaBySpace = new Map<string, { count: number; lastRank: string | undefined }>();
      const getSpaceTodayMeta = (spaceId: string) => {
        let meta = todayMetaBySpace.get(spaceId);
        if (!meta) {
          const existing = tabsInGroup(prev, spaceId, "today", undefined);
          meta = { count: existing.length, lastRank: existing[existing.length - 1]?.rank };
          todayMetaBySpace.set(spaceId, meta);
        }
        return meta;
      };

      const restoredTabs: BrowserStoreTab[] = [];
      const restoredIds: string[] = [];
      const newlySyncedIds: string[] = [];
      const openOps: BrowserRegistryOp[] = [];

      for (const entry of entriesToRestore) {
        const spaceId = prev.spaces[entry.tab.spaceId] ? entry.tab.spaceId : prev.activeSpaceId;
        const meta = getSpaceTodayMeta(spaceId);
        const reopenAsNewId = registryBridge !== null && !isTabPrivate(entry.tab) && isSyncableSharedTabUrl(entry.tab.url);
        const restoredId = reopenAsNewId ? allocateSharedId("tab") : entry.tab.browserId;
        const rank = reopenAsNewId ? rankBetweenOpt(meta.lastRank, null) : undefined;
        if (rank) meta.lastRank = rank;
        const restored: BrowserStoreTab = {
          ...entry.tab,
          browserId: restoredId,
          ...(reopenAsNewId ? { tabId: restoredId, state: "asleep", suspended: true } : {}),
          spaceId,
          section: "today",
          order: meta.count,
          ...(rank ? { rank } : {}),
          lastActiveAt: stamp,
        };
        meta.count += 1;
        delete restored.folderId;
        if (reopenAsNewId) delete restored.liveBrowserId;
        tabs[restoredId] = restored;
        activeBrowserIdBySpace[spaceId] = restoredId;
        restoredTabs.push(restored);
        restoredIds.push(restoredId);

        if (reopenAsNewId && registryBridge) {
          const safeFavicon = restored.faviconUrl && isSafeFaviconUrl(restored.faviconUrl) ? restored.faviconUrl : undefined;
          newlySyncedIds.push(restoredId);
          openOps.push({
            op: "openTab",
            tabId: restoredId,
            spaceId,
            ...(restored.profileId ? { profileId: restored.profileId } : {}),
            section: "today",
            ...(rank ? { rank } : {}),
            url: restored.url,
            title: restored.title,
            ...(safeFavicon ? { faviconUrl: safeFavicon } : {}),
            ...(restored.engine ? { engineHint: restored.engine } : {}),
            ...(registryBridge.localDeviceId ? { originMachineId: registryBridge.localDeviceId } : {}),
            isPrivate: false,
          });
        }
      }

      const archive = prev.archive.filter((_, index) => !matchedIndices.has(index));
      const restoredIdSet = new Set(restoredIds);
      // Last-restored tab ends up at index 0 of MRU, matching sequential restoreFromArchive calls.
      const mruPrefix = [...restoredIds].reverse();
      const mru = [...mruPrefix, ...prev.mru.filter((id) => !restoredIdSet.has(id))].slice(0, MAX_MRU_ENTRIES);

      commit({
        ...prev,
        archive,
        tabs,
        mru,
        activeBrowserIdBySpace,
      });
      if (registryBridge && openOps.length > 0) {
        for (const id of newlySyncedIds) syncedTabIds.add(id);
        enqueueRegistryTx(prev, openOps, {
          onRollback: () => {
            for (const id of newlySyncedIds) syncedTabIds.delete(id);
          },
        });
      }
      return restoredTabs;
    },

    touch(browserId) {
      const prev = getState();
      const tabKey = resolveTabKeyFromState(prev, browserId);
      const tab = tabKey ? prev.tabs[tabKey] : undefined;
      if (!tab || !tabKey) return failure("unknown-tab");
      const touched = { ...tab, lastActiveAt: now() };
      const splitSecondary = prev.splitSecondaryBySpace?.[tab.spaceId] === tabKey
        ? { ...prev.splitSecondaryBySpace, [tab.spaceId]: null }
        : prev.splitSecondaryBySpace;
      const nextState: BrowserStoreState = {
        ...prev,
        tabs: { ...prev.tabs, [tabKey]: touched },
        mru: [tabKey, ...prev.mru.filter((id) => id !== tabKey)].slice(0, MAX_MRU_ENTRIES),
        activeBrowserIdBySpace: { ...prev.activeBrowserIdBySpace, [tab.spaceId]: tabKey },
        // Picking the mini page as a tab moves it out of its card: one page is never shown twice.
        miniBrowserId: prev.miniBrowserId === tabKey ? null : prev.miniBrowserId,
        ...(splitSecondary ? { splitSecondaryBySpace: splitSecondary } : {}),
        focusedBrowserIdBySpace: { ...prev.focusedBrowserIdBySpace, [tab.spaceId]: tabKey },
      };
      const reaped = reapUnprotectedRemotelyClosedTabs(nextState);
      commit(reaped.state);
      for (const item of reaped.reaped) {
        registryBridge?.onRemoteTabClosed?.(item.entry, item.liveBrowserId);
      }
      return success(touched);
    },

    openSplit(spaceId, browserId) {
      const prev = getState();
      const targetSpaceId = spaceId ?? prev.activeSpaceId;
      if (!prev.spaces[targetSpaceId]) return null;
      const primaryId = selectActiveBrowserId(prev, targetSpaceId);
      if (!primaryId || !prev.tabs[primaryId]) return null;
      const existingSecondary = selectSplitSecondaryId(prev, targetSpaceId);
      if (existingSecondary && !browserId) return null;
      const candidateId = browserId !== undefined
        ? resolveTabKeyFromState(prev, browserId)
        : selectSplitCandidate(prev, targetSpaceId)?.browserId ?? null;
      if (!candidateId || candidateId === primaryId || candidateId === prev.miniBrowserId) return null;
      const candidate = prev.tabs[candidateId];
      if (!candidate || candidate.spaceId !== targetSpaceId) return null;
      setState((current) => ({
        ...current,
        splitSecondaryBySpace: { ...current.splitSecondaryBySpace, [targetSpaceId]: candidateId },
        focusedBrowserIdBySpace: {
          ...current.focusedBrowserIdBySpace,
          [targetSpaceId]: selectFocusedBrowserId(current, targetSpaceId) ?? primaryId,
        },
      }));
      return candidateId;
    },

    closeSplit(spaceId) {
      const prev = getState();
      const targetSpaceId = spaceId ?? prev.activeSpaceId;
      const primaryId = selectActiveBrowserId(prev, targetSpaceId);
      const secondaryId = selectSplitSecondaryId(prev, targetSpaceId);
      const nextState: BrowserStoreState = {
        ...prev,
        // On screen until now, so its idle time starts here, not at its last activation.
        ...(secondaryId && prev.tabs[secondaryId]
          ? { tabs: { ...prev.tabs, [secondaryId]: { ...prev.tabs[secondaryId], lastActiveAt: now() } } }
          : {}),
        ...(prev.splitSecondaryBySpace
          ? { splitSecondaryBySpace: { ...prev.splitSecondaryBySpace, [targetSpaceId]: null } }
          : {}),
        focusedBrowserIdBySpace: { ...prev.focusedBrowserIdBySpace, [targetSpaceId]: primaryId },
      };
      const reaped = reapUnprotectedRemotelyClosedTabs(nextState);
      commit(reaped.state);
      for (const item of reaped.reaped) {
        registryBridge?.onRemoteTabClosed?.(item.entry, item.liveBrowserId);
      }
    },

    swapSplit(spaceId) {
      const prev = getState();
      const targetSpaceId = spaceId ?? prev.activeSpaceId;
      const primaryId = selectActiveBrowserId(prev, targetSpaceId);
      const secondaryId = selectSplitSecondaryId(prev, targetSpaceId);
      if (!primaryId || !secondaryId) return false;
      const focusedId = selectFocusedBrowserId(prev, targetSpaceId);
      setState((current) => ({
        ...current,
        mru: [secondaryId, ...current.mru.filter((id) => id !== secondaryId)].slice(0, MAX_MRU_ENTRIES),
        activeBrowserIdBySpace: { ...current.activeBrowserIdBySpace, [targetSpaceId]: secondaryId },
        splitSecondaryBySpace: { ...current.splitSecondaryBySpace, [targetSpaceId]: primaryId },
        focusedBrowserIdBySpace: {
          ...current.focusedBrowserIdBySpace,
          [targetSpaceId]: focusedId === primaryId || focusedId === secondaryId ? focusedId : secondaryId,
        },
      }));
      return true;
    },

    focusSplitPane(browserId) {
      const prev = getState();
      const tabKey = resolveTabKeyFromState(prev, browserId);
      const tab = tabKey ? prev.tabs[tabKey] : undefined;
      if (!tab || !tabKey) return failure("unknown-tab");
      const spaceId = tab.spaceId;
      const primaryId = selectActiveBrowserId(prev, spaceId);
      const secondaryId = selectSplitSecondaryId(prev, spaceId);
      if (tabKey === primaryId || tabKey === secondaryId) {
        if (selectFocusedBrowserId(prev, spaceId) !== tabKey) {
          setState((current) => ({
            ...current,
            focusedBrowserIdBySpace: { ...current.focusedBrowserIdBySpace, [spaceId]: tabKey },
          }));
        }
        return success(tab);
      }
      // The mini page has its own card; touching it would open the same page in the main canvas.
      if (tabKey === prev.miniBrowserId) return success(tab);
      return actions.touch(tabKey);
    },

    setMini(browserId) {
      if (browserId === null) {
        setState((prev) => (prev.miniBrowserId === null ? prev : { ...prev, miniBrowserId: null }));
        return success(null);
      }
      const tabKey = resolveTabKeyFromState(getState(), browserId);
      if (!tabKey) return failure("unknown-tab");
      setState((prev) => (prev.miniBrowserId === tabKey ? prev : { ...prev, miniBrowserId: tabKey }));
      return success(tabKey);
    },

    promoteMini(spaceId) {
      const prev = getState();
      const miniBrowserId = prev.miniBrowserId;
      if (!miniBrowserId) return failure("unknown-tab");
      const tab = prev.tabs[miniBrowserId];
      if (!tab) return failure("unknown-tab");
      const targetSpaceId = spaceId ?? prev.activeSpaceId;
      if (!prev.spaces[targetSpaceId]) return failure("unknown-space");
      const targetSiblings = tabsInGroup(prev, targetSpaceId, "today", undefined).filter((t) => t.browserId !== miniBrowserId);
      const nextRank = registryBridge ? rankBetweenOpt(targetSiblings[targetSiblings.length - 1]?.rank, null) : tab.rank;
      const promoted: BrowserStoreTab = {
        ...tab,
        spaceId: targetSpaceId,
        section: "today",
        order: targetSiblings.length,
        ...(nextRank ? { rank: nextRank } : {}),
        lastActiveAt: now(),
      };
      delete promoted.folderId;
      commit({
        ...prev,
        tabs: { ...prev.tabs, [miniBrowserId]: promoted },
        miniBrowserId: null,
        mru: [miniBrowserId, ...prev.mru.filter((id) => id !== miniBrowserId)].slice(0, MAX_MRU_ENTRIES),
        activeBrowserIdBySpace: { ...prev.activeBrowserIdBySpace, [targetSpaceId]: miniBrowserId },
      });
      if (registryBridge && !isTabPrivate(promoted) && isSyncableSharedTabUrl(promoted.url)) {
        if (syncedTabIds.has(miniBrowserId)) {
          enqueueRegistryTx(prev, [{
            op: "moveTab",
            tabId: miniBrowserId,
            spaceId: targetSpaceId,
            section: "today",
            folderId: null,
            ...(nextRank ? { rank: nextRank } : {}),
          }]);
        } else {
          syncedTabIds.add(miniBrowserId);
          enqueueRegistryTx(
            prev,
            [{
              op: "openTab",
              tabId: miniBrowserId,
              spaceId: targetSpaceId,
              ...(promoted.profileId ? { profileId: promoted.profileId } : {}),
              section: "today",
              ...(nextRank ? { rank: nextRank } : {}),
              url: promoted.url,
              title: promoted.title,
              ...(registryBridge.localDeviceId ? { originMachineId: registryBridge.localDeviceId } : {}),
              isPrivate: false,
            }],
            { onRollback: () => syncedTabIds.delete(miniBrowserId) },
          );
        }
      }
      return success(promoted);
    },

    attachSplit(browserId, attachment) {
      const prev = getState();
      const tabKey = resolveTabKeyFromState(prev, browserId);
      if (!tabKey) return failure("unknown-tab");
      const next: BrowserSplitAttachment = {
        workspaceId: attachment.workspaceId,
        tabId: attachment.tabId,
        leafId: attachment.leafId,
      };
      setState((current) => ({ ...current, splitAttachments: { ...current.splitAttachments, [tabKey]: next } }));
      return success(next);
    },

    detachSplit(browserId) {
      const prev = getState();
      const tabKey = resolveTabKeyFromState(prev, browserId) ?? browserId;
      if (!prev.splitAttachments[tabKey]) return false;
      const splitAttachments = { ...prev.splitAttachments };
      delete splitAttachments[tabKey];
      setState((current) => ({ ...current, splitAttachments }));
      return true;
    },

    detachAllForWorkspace(workspaceId) {
      const prev = getState();
      const splitAttachments: Record<string, BrowserSplitAttachment> = {};
      let removed = 0;
      for (const [browserId, attachment] of Object.entries(prev.splitAttachments)) {
        if (attachment.workspaceId === workspaceId) {
          removed += 1;
          continue;
        }
        splitAttachments[browserId] = attachment;
      }
      if (removed > 0) setState((current) => ({ ...current, splitAttachments }));
      return removed;
    },

    dismissMediaSession(sessionId) {
      const id = sessionId.trim();
      if (!id) return;
      setState((prev) => (prev.dismissedMediaSessionIds.includes(id)
        ? prev
        : {
            ...prev,
            // A dismissal only matters until the session ends, so the list is a bounded
            // history rather than an ever-growing log of every track ever dismissed.
            dismissedMediaSessionIds: [...prev.dismissedMediaSessionIds, id].slice(-MAX_DISMISSED_MEDIA_SESSIONS),
          }));
    },

    updateTabPageState(browserId, pageState) {
      const prev = getState();
      const tabKey = resolveTabKeyFromState(prev, browserId);
      const tab = tabKey ? prev.tabs[tabKey] : undefined;
      if (!tab || !tabKey) return failure("unknown-tab");
      const clean = pageState === null ? null : sanitizePageState(pageState);
      if (pageState !== null && clean === null) return success(tab);
      const next: BrowserStoreTab = { ...tab };
      if (clean) next.pageState = clean;
      else delete next.pageState;
      commit({ ...prev, tabs: { ...prev.tabs, [tabKey]: next } });
      if (registryBridge && !isTabPrivate(tab) && syncedTabIds.has(tabKey)) {
        enqueueRegistryTx(prev, [{ op: "updateTabPageState", tabId: tabKey, pageState: clean }]);
      }
      return success(next);
    },

    setTabRuntimeFlags(browserId, flags) {
      const prev = getState();
      const tabKey = resolveTabKeyFromState(prev, browserId);
      const tab = tabKey ? prev.tabs[tabKey] : undefined;
      if (!tab || !tabKey) return failure("unknown-tab");
      const nextTab: BrowserStoreTab = { ...tab };
      if (typeof flags.playingMedia === "boolean") nextTab.playingMedia = flags.playingMedia;
      if (typeof flags.hasUnsavedInput === "boolean") nextTab.hasUnsavedInput = flags.hasUnsavedInput;
      const unchanged =
        nextTab.playingMedia === tab.playingMedia
        && nextTab.hasUnsavedInput === tab.hasUnsavedInput;
      const candidate: BrowserStoreState = unchanged
        ? prev
        : { ...prev, tabs: { ...prev.tabs, [tabKey]: nextTab } };
      const reaped = reapUnprotectedRemotelyClosedTabs(candidate);
      if (reaped.state !== prev) {
        commit(reaped.state);
      }
      for (const item of reaped.reaped) {
        registryBridge?.onRemoteTabClosed?.(item.entry, item.liveBrowserId);
      }
      return success(reaped.state.tabs[tabKey] ?? nextTab);
    },

    acceptRemoteNavigation(browserId) {
      const prev = getState();
      const tabKey = resolveTabKeyFromState(prev, browserId);
      const tab = tabKey ? prev.tabs[tabKey] : undefined;
      if (!tab || !tabKey || !tab.pendingRemoteNavigation) return failure("unknown-tab");
      const acceptedUrl = tab.pendingRemoteNavigation.url;
      const next: BrowserStoreTab = {
        ...tab,
        url: acceptedUrl,
        ...(tab.pendingRemoteNavigation.title ? { title: tab.pendingRemoteNavigation.title } : {}),
      };
      delete next.pendingRemoteNavigation;
      delete next.dismissedRemoteNavigationUrl;
      delete next.hasUnsavedInput;
      commit({ ...prev, tabs: { ...prev.tabs, [tabKey]: next } });
      return success({ tab: next, url: acceptedUrl });
    },

    dismissRemoteNavigation(browserId) {
      const prev = getState();
      const tabKey = resolveTabKeyFromState(prev, browserId);
      const tab = tabKey ? prev.tabs[tabKey] : undefined;
      if (!tab || !tabKey) return failure("unknown-tab");
      if (!tab.pendingRemoteNavigation) return success(tab);
      const next: BrowserStoreTab = {
        ...tab,
        dismissedRemoteNavigationUrl: tab.pendingRemoteNavigation.url,
      };
      delete next.pendingRemoteNavigation;
      commit({ ...prev, tabs: { ...prev.tabs, [tabKey]: next } });
      return success(next);
    },

    undoRemoteClose(oldTabId) {
      const prev = getState();
      const openKey = resolveTabKeyFromState(prev, oldTabId);
      const openTab = openKey && prev.tabs[openKey]?.remotelyClosed ? prev.tabs[openKey] : undefined;
      const archiveIndex = openTab
        ? -1
        : prev.archive.findIndex((entry) => entry.tab.browserId === oldTabId || entry.tab.tabId === oldTabId);
      const sourceTab = openTab ?? (archiveIndex >= 0 ? prev.archive[archiveIndex].tab : undefined);
      if (!sourceTab) return failure("unknown-archive-entry");

      const spaceId = prev.spaces[sourceTab.spaceId] ? sourceTab.spaceId : prev.activeSpaceId;
      const section: BrowserSection = sourceTab.section === "favorite" && firstFavoriteCount() >= MAX_FAVORITES
        ? "today"
        : sourceTab.section;
      const folderId = section === "pinned"
        && sourceTab.folderId
        && prev.folders[sourceTab.folderId]?.spaceId === spaceId
        ? sourceTab.folderId
        : undefined;
      const siblings = tabsInGroup(prev, spaceId, section, folderId).filter((t) => t.browserId !== openKey);
      const rank = sourceTab.rank && isValidRank(sourceTab.rank)
        ? sourceTab.rank
        : (registryBridge !== null || prev.registryMode === "registry")
          ? rankBetweenOpt(siblings[siblings.length - 1]?.rank, null)
          : sourceTab.rank;

      // Closing a tab is final for its old `tabId`: reopening ALWAYS creates a brand-new `tabId`.
      let newTabId = (registryBridge !== null || prev.registryMode === "registry") && !hasCustomCreateId
        ? createRegistryUuid()
        : allocateSharedId("tab");
      if (newTabId === oldTabId || newTabId === openKey || prev.tabs[newTabId]) {
        newTabId = createRegistryUuid();
      }

      const wasLive = Boolean(openTab && (openTab.state === "live" || !openTab.suspended));
      const liveBrowserId = wasLive ? (openTab?.liveBrowserId ?? openTab?.browserId) : undefined;
      const reopened: BrowserStoreTab = {
        ...(wasLive ? { ...sourceTab } : withoutLiveState(sourceTab)),
        browserId: newTabId,
        tabId: newTabId,
        spaceId,
        section,
        order: sourceTab.order ?? siblings.length,
        ...(rank ? { rank } : {}),
        ...(prev.registryMode === "registry" || registryBridge !== null
          ? {
              state: wasLive ? "live" : "asleep",
              suspended: !wasLive,
            }
          : { suspended: !wasLive && Boolean(sourceTab.suspended) }),
        lastActiveAt: now(),
      };
      delete reopened.remotelyClosed;
      if (folderId) reopened.folderId = folderId;
      else delete reopened.folderId;
      if (wasLive && liveBrowserId) {
        reopened.liveBrowserId = liveBrowserId;
        reopened.instanceOwner = openTab?.instanceOwner ?? "desktop";
      } else {
        delete reopened.liveBrowserId;
      }

      const tabs: Record<string, BrowserStoreTab> = { ...prev.tabs };
      if (openKey) delete tabs[openKey];
      tabs[newTabId] = reopened;

      const remapId = (id: string | null) => (openKey && id === openKey ? newTabId : id);
      const activeBrowserIdBySpace: Record<string, string | null> = {};
      for (const [sid, bid] of Object.entries(prev.activeBrowserIdBySpace)) {
        activeBrowserIdBySpace[sid] = remapId(bid);
      }
      const splitSecondaryBySpace = prev.splitSecondaryBySpace
        ? Object.fromEntries(Object.entries(prev.splitSecondaryBySpace).map(([sid, bid]) => [sid, remapId(bid)]))
        : undefined;
      const focusedBrowserIdBySpace = prev.focusedBrowserIdBySpace
        ? Object.fromEntries(Object.entries(prev.focusedBrowserIdBySpace).map(([sid, bid]) => [sid, remapId(bid)]))
        : undefined;
      const splitAttachments: Record<string, BrowserSplitAttachment> = {};
      for (const [bid, att] of Object.entries(prev.splitAttachments)) {
        splitAttachments[openKey && bid === openKey ? newTabId : bid] = att;
      }
      const mru = openKey
        ? prev.mru.map((id) => (id === openKey ? newTabId : id)).slice(0, MAX_MRU_ENTRIES)
        : prev.mru;
      const archive = archiveIndex >= 0
        ? prev.archive.filter((_, index) => index !== archiveIndex)
        : prev.archive;

      commit({
        ...prev,
        tabs,
        archive,
        mru,
        activeBrowserIdBySpace,
        ...(splitSecondaryBySpace ? { splitSecondaryBySpace } : {}),
        ...(focusedBrowserIdBySpace ? { focusedBrowserIdBySpace } : {}),
        miniBrowserId: remapId(prev.miniBrowserId),
        splitAttachments,
      });

      if (registryBridge && !isTabPrivate(reopened) && isSyncableSharedTabUrl(reopened.url)) {
        const safeFavicon = reopened.faviconUrl && isSafeFaviconUrl(reopened.faviconUrl)
          ? reopened.faviconUrl
          : undefined;
        syncedTabIds.add(newTabId);
        const ops: BrowserRegistryOp[] = [{
          op: "openTab",
          tabId: newTabId,
          spaceId,
          ...(reopened.profileId ? { profileId: reopened.profileId } : {}),
          section,
          ...(folderId ? { folderId } : {}),
          ...(rank ? { rank } : {}),
          url: reopened.url,
          title: reopened.title,
          ...(safeFavicon ? { faviconUrl: safeFavicon } : {}),
          ...(reopened.engine ? { engineHint: reopened.engine } : {}),
          ...(registryBridge.localDeviceId
            ? { originMachineId: registryBridge.localDeviceId }
            : sourceTab.originMachineId
              ? { originMachineId: sourceTab.originMachineId }
              : {}),
          ...(reopened.originWorkspaceKey ? { originWorkspaceKey: reopened.originWorkspaceKey } : {}),
          ...(reopened.pageState ? { pageState: reopened.pageState } : {}),
          isPrivate: false,
        }];
        if (wasLive && liveBrowserId) {
          ops.push({
            op: "upsertInstance",
            tabId: newTabId,
            browserId: liveBrowserId,
            owner: reopened.instanceOwner ?? "desktop",
            state: "live",
            isAgentTab: false,
            ...(reopened.profileId ? { profileId: reopened.profileId } : {}),
            url: reopened.url,
            title: reopened.title,
          });
        }
        enqueueRegistryTx(prev, ops, { onRollback: () => syncedTabIds.delete(newTabId) });
      }
      return success(reopened);
    },

    dismissRemotelyClosedTab(browserId) {
      const prev = getState();
      const tabKey = resolveTabKeyFromState(prev, browserId);
      const tab = tabKey ? prev.tabs[tabKey] : undefined;
      if (!tab || !tabKey || !tab.remotelyClosed) return failure("unknown-tab");
      const next = removeTab(tab);
      const archiveEntry: BrowserArchiveEntry = {
        tab: withoutLiveState(tab),
        archivedAt: tab.remotelyClosed.closedAt || now(),
        reason: "remote-closed",
        closedOnMachine: tab.remotelyClosed.machineName,
      };
      const alreadyArchived = next.archive.some((entry) => entry.tab.browserId === tabKey);
      commit({
        ...next,
        archive: alreadyArchived ? next.archive : [archiveEntry, ...next.archive],
      });
      return success({ tab, archived: !alreadyArchived });
    },

    reapRemotelyClosedTabs() {
      const prev = getState();
      const reaped = reapUnprotectedRemotelyClosedTabs(prev);
      if (reaped.reaped.length === 0) return [];
      commit(reaped.state);
      for (const item of reaped.reaped) {
        registryBridge?.onRemoteTabClosed?.(item.entry, item.liveBrowserId);
      }
      return reaped.reaped.map((item) => item.entry);
    },

    keepAgentTab(tabId, requestedSpaceId) {
      const prev = getState();
      const agentTab = (prev.agentTabs ?? []).find(
        (candidate) => candidate.tabId === tabId || candidate.browserId === tabId,
      );
      if (!agentTab) return failure("unknown-tab");
      const targetSpaceId = requestedSpaceId && prev.spaces[requestedSpaceId]
        ? requestedSpaceId
        : prev.activeSpaceId;
      const targetSpace = prev.spaces[targetSpaceId];
      if (!targetSpace) return failure("unknown-space");

      const newTabId = (registryBridge !== null || prev.registryMode === "registry") && !hasCustomCreateId
        ? createRegistryUuid()
        : allocateSharedId("tab");
      const existingToday = tabsInGroup(prev, targetSpaceId, "today", undefined);
      const nextOrder = existingToday.length;
      const lastRank = existingToday[existingToday.length - 1]?.rank;
      const rank = lastRank ? rankAfter(lastRank) : rankInitial();
      const profileId = agentTab.profileId && !isPrivateBrowserProfileId(agentTab.profileId)
        ? agentTab.profileId
        : targetSpace.profileId ?? DEFAULT_PROFILE_ID;
      const url = agentTab.url?.trim() || "about:blank";
      const title = agentTab.title?.trim() || "";
      const isLive = agentTab.state === "live";

      const keptTab: BrowserStoreTab = {
        browserId: newTabId,
        tabId: newTabId,
        spaceId: targetSpaceId,
        profileId,
        section: "today",
        order: nextOrder,
        rank,
        url,
        title,
        lastActiveAt: now(),
        state: agentTab.state,
        liveBrowserId: agentTab.browserId,
        instanceOwner: agentTab.owner,
        suspended: !isLive,
        private: false,
        agentControlled: false,
        ...(registryBridge?.localDeviceId ? { originMachineId: registryBridge.localDeviceId } : {}),
      };

      const nextAgentTabs = (prev.agentTabs ?? []).filter(
        (candidate) => candidate.tabId !== agentTab.tabId,
      );
      commit({
        ...prev,
        tabs: { ...prev.tabs, [newTabId]: keptTab },
        agentTabs: nextAgentTabs,
        activeBrowserIdBySpace: { ...prev.activeBrowserIdBySpace, [targetSpaceId]: newTabId },
        mru: [newTabId, ...prev.mru.filter((id) => id !== newTabId)].slice(0, MAX_MRU_ENTRIES),
      });

      if (registryBridge) {
        syncedTabIds.add(newTabId);
        enqueueRegistryTx(
          prev,
          [
            {
              op: "keepAgentTab",
              tabId: agentTab.tabId,
              newTabId,
              spaceId: targetSpaceId,
              profileId,
              section: "today",
              rank,
              ...(registryBridge.localDeviceId ? { originMachineId: registryBridge.localDeviceId } : {}),
            },
          ],
          { onRollback: () => syncedTabIds.delete(newTabId) },
        );
      }

      return success(keptTab);
    },
  };

  return {
    ...actions,
    getState,
    subscribe,
    setState,
    attachRegistry,
    hydrateFromRegistrySnapshot,
    remapLocalIds,
    flushRegistryOps,
    clearRegistryError,
    flushPersist,
    reset() {
      registryBridge = null;
      registryRevision = undefined;
      inFlightOps = 0;
      opQueue = Promise.resolve();
      syncedTabIds.clear();
      locallyClosedTabIds.clear();
      restoredLocalTabMeta = {};
      commit(createDefaultBrowserState());
      flushPersist();
    },
  };
}

export function shallowArrayEqual<T>(a: readonly T[], b: readonly T[]): boolean {
  if (a === b) return true;
  if (a.length !== b.length) return false;
  for (let i = 0; i < a.length; i += 1) {
    if (!Object.is(a[i], b[i])) return false;
  }
  return true;
}

export function shallowObjectEqual<T extends Record<string, unknown>>(a: T, b: T): boolean {
  if (a === b) return true;
  const aKeys = Object.keys(a);
  const bKeys = Object.keys(b);
  if (aKeys.length !== bKeys.length) return false;
  for (let i = 0; i < aKeys.length; i += 1) {
    const key = aKeys[i]!;
    if (!Object.prototype.hasOwnProperty.call(b, key) || !Object.is(a[key], b[key])) return false;
  }
  return true;
}

const DEFAULT_PROFILE_LIST: BrowserSharedProfile[] = [
  { id: DEFAULT_PROFILE_ID, name: DEFAULT_PROFILE_NAME, order: 0, rank: "" },
];
const EMPTY_FOLDERS: BrowserFolder[] = [];
const EMPTY_TABS: BrowserStoreTab[] = [];
const EMPTY_AGENT_TABS: readonly BrowserAgentTab[] = [];

const profileListCache = new WeakMap<Record<string, BrowserSharedProfile>, BrowserSharedProfile[]>();
const spaceListCache = new WeakMap<Record<string, BrowserSpace>, BrowserSpace[]>();
const foldersBySpaceCache = new WeakMap<Record<string, BrowserFolder>, Map<string, BrowserFolder[]>>();

type TabsSectionIndex = {
  favorites: BrowserStoreTab[];
  favoritesSorted: boolean;
  byGroup: Map<string, BrowserStoreTab[]>;
  sortedGroups: Set<string>;
};

const tabsIndexCache = new WeakMap<Record<string, BrowserStoreTab>, TabsSectionIndex>();
const mruTabsCache = new WeakMap<Record<string, BrowserStoreTab>, WeakMap<readonly string[], BrowserStoreTab[]>>();

function getTabsIndex(tabs: Record<string, BrowserStoreTab>): TabsSectionIndex {
  let index = tabsIndexCache.get(tabs);
  if (index) return index;
  const favorites: BrowserStoreTab[] = [];
  const byGroup = new Map<string, BrowserStoreTab[]>();
  for (const id in tabs) {
    const tab = tabs[id];
    if (tab.section === "favorite") {
      favorites.push(tab);
    }
    const key = groupKey(tab.spaceId, tab.section, tab.section === "pinned" ? tab.folderId : undefined);
    let bucket = byGroup.get(key);
    if (!bucket) {
      bucket = [];
      byGroup.set(key, bucket);
    }
    bucket.push(tab);
  }
  index = {
    favorites,
    favoritesSorted: false,
    byGroup,
    sortedGroups: new Set<string>(),
  };
  tabsIndexCache.set(tabs, index);
  return index;
}

export function selectProfileList(state: BrowserStoreState): BrowserSharedProfile[] {
  if (!state.profiles) return DEFAULT_PROFILE_LIST;
  let cached = profileListCache.get(state.profiles);
  if (!cached) {
    cached = sortProfiles(state.profiles);
    profileListCache.set(state.profiles, cached);
  }
  return cached;
}

export function selectAgentTabs(state: BrowserStoreState): readonly BrowserAgentTab[] {
  return state.agentTabs ?? EMPTY_AGENT_TABS;
}

export function resolveTabByAnyId(state: BrowserStoreState, id: string): BrowserStoreTab | undefined {
  const key = resolveTabKeyFromState(state, id);
  return key ? state.tabs[key] : undefined;
}

export function selectSpaceList(state: BrowserStoreState): BrowserSpace[] {
  let cached = spaceListCache.get(state.spaces);
  if (!cached) {
    cached = sortSpaces(state.spaces);
    spaceListCache.set(state.spaces, cached);
  }
  return cached;
}

const SELECTOR_CACHE_MAX_KEYS = 64;
const stableTabArrayCache = new Map<string, BrowserStoreTab[]>();

function stabilizeTabArray(key: string, next: BrowserStoreTab[]): BrowserStoreTab[] {
  const prev = stableTabArrayCache.get(key);
  if (prev && shallowArrayEqual(prev, next)) return prev;
  if (stableTabArrayCache.size >= SELECTOR_CACHE_MAX_KEYS) {
    stableTabArrayCache.clear();
  }
  stableTabArrayCache.set(key, next);
  return next;
}

export function selectTabsInSection(
  state: BrowserStoreState,
  spaceId: string,
  section: BrowserSection,
  folderId?: string,
): BrowserStoreTab[] {
  const index = getTabsIndex(state.tabs);
  const key = groupKey(spaceId, section, section === "pinned" ? folderId : undefined);
  const bucket = index.byGroup.get(key);
  if (!bucket || bucket.length === 0) return EMPTY_TABS;
  if (!index.sortedGroups.has(key)) {
    const sorted = stabilizeTabArray(`section:${key}`, sortTabs(bucket));
    index.byGroup.set(key, sorted);
    index.sortedGroups.add(key);
    return sorted;
  }
  return bucket;
}

export function selectFavoriteTabs(state: BrowserStoreState): BrowserStoreTab[] {
  const index = getTabsIndex(state.tabs);
  if (index.favorites.length === 0) return EMPTY_TABS;
  if (!index.favoritesSorted) {
    index.favorites = stabilizeTabArray("favorite", sortTabs(index.favorites));
    index.favoritesSorted = true;
  }
  return index.favorites;
}

export function selectPinnedTabs(state: BrowserStoreState, spaceId: string = state.activeSpaceId): BrowserStoreTab[] {
  return selectTabsInSection(state, spaceId, "pinned", undefined);
}

export function selectTodayTabs(state: BrowserStoreState, spaceId: string = state.activeSpaceId): BrowserStoreTab[] {
  return selectTabsInSection(state, spaceId, "today", undefined);
}

export function selectFolders(state: BrowserStoreState, spaceId: string = state.activeSpaceId): BrowserFolder[] {
  let bySpace = foldersBySpaceCache.get(state.folders);
  if (!bySpace) {
    bySpace = new Map<string, BrowserFolder[]>();
    for (const folder of sortFolders(state.folders)) {
      let bucket = bySpace.get(folder.spaceId);
      if (!bucket) {
        bucket = [];
        bySpace.set(folder.spaceId, bucket);
      }
      bucket.push(folder);
    }
    foldersBySpaceCache.set(state.folders, bySpace);
  }
  return bySpace.get(spaceId) ?? EMPTY_FOLDERS;
}

export function selectMruTabs(state: BrowserStoreState): BrowserStoreTab[] {
  let byMru = mruTabsCache.get(state.tabs);
  if (!byMru) {
    byMru = new WeakMap<readonly string[], BrowserStoreTab[]>();
    mruTabsCache.set(state.tabs, byMru);
  }
  let cached = byMru.get(state.mru);
  if (cached) return cached;
  const recent: BrowserStoreTab[] = [];
  const used = new Set<string>();
  for (let i = 0; i < state.mru.length; i += 1) {
    const browserId = state.mru[i]!;
    if (used.has(browserId)) continue;
    used.add(browserId);
    const tab = state.tabs[browserId];
    if (tab) recent.push(tab);
  }
  const rest: BrowserStoreTab[] = [];
  for (const id in state.tabs) {
    if (!used.has(id)) rest.push(state.tabs[id]);
  }
  rest.sort((left, right) => right.lastActiveAt - left.lastActiveAt || left.order - right.order);
  cached = recent.length === 0 ? rest : rest.length === 0 ? recent : [...recent, ...rest];
  byMru.set(state.mru, cached);
  return cached;
}

export function selectActiveBrowserId(state: BrowserStoreState, spaceId: string = state.activeSpaceId): string | null {
  return state.activeBrowserIdBySpace[spaceId] ?? null;
}

export function selectSplitSecondaryId(state: BrowserStoreState, spaceId: string = state.activeSpaceId): string | null {
  const primaryId = selectActiveBrowserId(state, spaceId);
  const candidateId = state.splitSecondaryBySpace?.[spaceId] ?? null;
  if (!candidateId || candidateId === primaryId || candidateId === state.miniBrowserId) return null;
  const candidate = state.tabs[candidateId];
  return candidate && candidate.spaceId === spaceId ? candidateId : null;
}

export function selectFocusedBrowserId(state: BrowserStoreState, spaceId: string = state.activeSpaceId): string | null {
  const primaryId = selectActiveBrowserId(state, spaceId);
  const secondaryId = selectSplitSecondaryId(state, spaceId);
  const candidate = state.focusedBrowserIdBySpace?.[spaceId] ?? null;
  if (candidate && (candidate === primaryId || candidate === secondaryId)) return candidate;
  return primaryId ?? secondaryId;
}

export function selectSplitCandidate(state: BrowserStoreState, spaceId: string = state.activeSpaceId): BrowserStoreTab | null {
  const primaryId = selectActiveBrowserId(state, spaceId);
  const secondaryId = selectSplitSecondaryId(state, spaceId);
  return selectMruTabs(state).find(
    (tab) => tab.spaceId === spaceId && tab.browserId !== state.miniBrowserId && tab.browserId !== primaryId && tab.browserId !== secondaryId,
  ) ?? null;
}

/** The single global store every browser surface reads from. */
export const browserStore = createBrowserStore();

/**
 * Subscribes to the global store with a selector. Selectors must return a stable reference for
 * unchanged state (pick a tab, a list built by the exported selectors, or a primitive) - the
 * snapshot is cached per state object so React does not re-render on identity churn. The
 * selector lives in a ref, so an inline arrow function does not resubscribe on every render.
 */
export function useBrowserStore<T = BrowserStoreState>(
  selector: (state: BrowserStoreState) => T = (state) => state as unknown as T,
  store: BrowserStore = browserStore,
  isEqual: (a: T, b: T) => boolean = Object.is,
): T {
  const selectorRef = useRef(selector);
  selectorRef.current = selector;
  const isEqualRef = useRef(isEqual);
  isEqualRef.current = isEqual;
  // Track render epochs so prop/state-driven re-renders re-evaluate inline selectors that
  // close over local props/state, while repeated getSnapshot() calls within the same render
  // (or store commits that leave the selected slice equal) return the cached reference.
  const renderEpochRef = useRef(0);
  renderEpochRef.current += 1;
  const cacheRef = useRef<{ store: BrowserStore; state: BrowserStoreState; epoch: number; value: T } | null>(null);
  const getSnapshot = useCallback(() => {
    const current = store.getState();
    const epoch = renderEpochRef.current;
    const cached = cacheRef.current;
    if (cached && cached.store === store && cached.state === current && cached.epoch === epoch) {
      return cached.value;
    }
    const value = selectorRef.current(current);
    if (cached && cached.store === store && isEqualRef.current(cached.value, value)) {
      cacheRef.current = { store, state: current, epoch, value: cached.value };
      return cached.value;
    }
    cacheRef.current = { store, state: current, epoch, value };
    return value;
  }, [store]);
  return useSyncExternalStore(store.subscribe, getSnapshot, getSnapshot);
}

/**
 * Like `useBrowserStore`, but preserves the previous array reference when every element in the
 * newly selected array is `Object.is`-identical. Prevents unrelated store mutations (such as a
 * background tab's title/loading update) from cascading re-renders into list sections whose items
 * did not change.
 */
export function useBrowserStoreArray<T>(
  selector: (state: BrowserStoreState) => T[],
  store: BrowserStore = browserStore,
  _cacheKey?: unknown,
): T[] {
  return useBrowserStore(selector, store, shallowArrayEqual);
}

/**
 * Legacy sources are the persisted workspace session (`PersistedWorkspaceSession`) or a live
 * `WorkspaceState`; both expose the same layout shape (`tabs`, `layoutsByTabId[..].contentsByLeafId`).
 * Reading them structurally keeps this store decoupled from `workspaceStore.ts`.
 */
type LegacyCollection = {
  tabs: BrowserStoreTab[];
  splitAttachments: Record<string, BrowserSplitAttachment>;
};

type LegacyBrowserRecord = {
  browserId: string;
  url: string;
  title: string;
  worktreePath?: string;
  worktreeLabel?: string;
  engine?: BrowserEngine;
};

function readLegacyBrowser(raw: Record<string, unknown>): LegacyBrowserRecord | null {
  const nested = asRecord(raw.browser) ?? raw;
  const browserId = readString(nested.browserId);
  if (!browserId) return null;
  // Private profiles are never persisted; a legacy row that still carries one must not surface.
  if (isPrivateBrowserProfileId(readString(nested.profileId))) return null;
  const engine = normalizePersistedEngine(nested.engine);
  const worktreePath = readString(raw.worktreePath) ?? readString(nested.worktreePath);
  const worktreeLabel = readString(nested.worktreeLabel) ?? readString(raw.worktreeLabel);
  return {
    browserId,
    url: readString(nested.url) ?? "about:blank",
    title: readString(nested.title) ?? "",
    ...(worktreePath ? { worktreePath } : {}),
    ...(worktreeLabel ? { worktreeLabel } : {}),
    ...(engine ? { engine } : {}),
  };
}

function legacyWorkspaces(persisted: unknown): Array<{ workspaceId: string; workspace: Record<string, unknown> }> {
  const root = asRecord(persisted);
  if (!root) return [];
  const workspaces = asRecord(root.workspaces);
  if (!workspaces) return [{ workspaceId: readString(root.workspaceId) ?? "", workspace: root }];
  const result: Array<{ workspaceId: string; workspace: Record<string, unknown> }> = [];
  for (const [key, value] of Object.entries(workspaces)) {
    const workspace = asRecord(value);
    if (!workspace) continue;
    result.push({ workspaceId: readString(workspace.workspaceId) ?? key, workspace });
  }
  return result;
}

function legacyLayouts(
  workspace: Record<string, unknown>,
): Array<{ worktreePath: string | null; layout: Record<string, unknown> }> {
  const result: Array<{ worktreePath: string | null; layout: Record<string, unknown> }> = [];
  const layout = asRecord(workspace.layout);
  if (layout) result.push({ worktreePath: readString(workspace.activeWorktreePath) ?? null, layout });
  for (const [path, value] of Object.entries(asRecord(workspace.worktreeLayouts) ?? {})) {
    const worktreeLayout = asRecord(value);
    if (worktreeLayout) result.push({ worktreePath: path, layout: worktreeLayout });
  }
  return result;
}

function collectRawLegacyBrowsers(persisted: unknown): {
  tabs: Array<LegacyBrowserRecord & { workspaceId: string; worktreePath?: string }>;
  leaves: Array<{ workspaceId: string; tabId: string; leafId: string; browser: LegacyBrowserRecord }>;
} {
  const tabs: Array<LegacyBrowserRecord & { workspaceId: string; worktreePath?: string }> = [];
  const leaves: Array<{ workspaceId: string; tabId: string; leafId: string; browser: LegacyBrowserRecord }> = [];

  /** Browser panes of one leaf map; `tabId` is the layout tab that owns them. */
  const collectLeaves = (
    workspaceId: string,
    tabId: string,
    contents: Record<string, unknown> | null,
    layoutWorktreePath: string | null,
  ) => {
    if (!contents) return;
    for (const [leafId, content] of Object.entries(contents)) {
      const record = asRecord(content);
      if (!record || record.kind !== "browser") continue;
      const browser = readLegacyBrowser(record);
      if (!browser) continue;
      const path = browser.worktreePath ?? layoutWorktreePath ?? undefined;
      leaves.push({
        workspaceId,
        tabId,
        leafId,
        browser: { ...browser, ...(path ? { worktreePath: path } : {}) },
      });
    }
  };

  for (const { workspaceId, workspace } of legacyWorkspaces(persisted)) {
    for (const { worktreePath, layout } of legacyLayouts(workspace)) {
      for (const candidate of Array.isArray(layout.tabs) ? layout.tabs : []) {
        const record = asRecord(candidate);
        if (!record) continue;
        // Standalone browser tabs persist their identity on the tab record itself.
        const standalone = record.kind === "browser" || asRecord(record.browser)?.browserId !== undefined;
        if (standalone) {
          const browser = readLegacyBrowser(record);
          if (!browser) continue;
          const path = browser.worktreePath ?? worktreePath ?? undefined;
          tabs.push({ ...browser, workspaceId, ...(path ? { worktreePath: path } : {}) });
          continue;
        }
        // A split browser pane lives on the owning terminal tab: v3 nests it under `terminal`,
        // v1 compatibility records keep the same leaf map directly on the tab.
        const tabId = readString(record.id);
        if (!tabId) continue;
        collectLeaves(workspaceId, tabId, asRecord(asRecord(record.terminal)?.contentsByLeafId), worktreePath);
        collectLeaves(workspaceId, tabId, asRecord(record.contentsByLeafId), worktreePath);
      }
      // In-memory layouts keep the per-tab pane tree beside the tab list.
      for (const [tabId, value] of Object.entries(asRecord(layout.layoutsByTabId) ?? {})) {
        collectLeaves(workspaceId, tabId, asRecord(asRecord(value)?.contentsByLeafId), worktreePath);
      }
    }
  }
  return { tabs, leaves };
}

/**
 * Pure, idempotent collection of legacy worktree browser tabs and browser leaves into Today of the
 * given Space. Tabs keep their `browserId`, so existing worktree splits point at the same session.
 */
export function collectLegacyBrowserTabs(
  persistedWorkspaceState: unknown,
  options: { spaceId?: string; now?: number } = {},
): LegacyCollection {
  const spaceId = options.spaceId ?? DEFAULT_SPACE_ID;
  const stamp = options.now ?? Date.now();
  const { tabs: rawTabs, leaves } = collectRawLegacyBrowsers(persistedWorkspaceState);
  const tabs: BrowserStoreTab[] = [];
  const seen = new Set<string>();
  const splitAttachments: Record<string, BrowserSplitAttachment> = {};

  const push = (browser: LegacyBrowserRecord & { workspaceId: string; worktreePath?: string }) => {
    if (seen.has(browser.browserId)) return;
    seen.add(browser.browserId);
    const tab: BrowserStoreTab = {
      browserId: browser.browserId,
      spaceId,
      url: browser.url,
      title: browser.title,
      section: "today",
      order: tabs.length,
      lastActiveAt: stamp,
    };
    if (browser.worktreePath) {
      tab.worktreeTag = {
        workspaceId: browser.workspaceId,
        worktreePath: browser.worktreePath,
        ...(browser.worktreeLabel ? { label: browser.worktreeLabel } : {}),
      };
    }
    if (browser.engine) tab.engine = browser.engine;
    tabs.push(tab);
  };

  for (const browser of rawTabs) push(browser);

  for (const leaf of leaves) {
    push({ ...leaf.browser, workspaceId: leaf.workspaceId });
    if (splitAttachments[leaf.browser.browserId]) continue;
    splitAttachments[leaf.browser.browserId] = {
      workspaceId: leaf.workspaceId,
      tabId: leaf.tabId,
      leafId: leaf.leafId,
    };
  }

  return { tabs, splitAttachments };
}

/**
 * Pure migration: the full store state a fresh install would get from persisted workspace layouts.
 * Running it twice over the same input yields deep-equal state.
 */
export function migrateLegacyBrowserTabs(
  persistedWorkspaceState: unknown,
  options: { now?: number; spaceId?: string } = {},
): BrowserStoreState {
  const spaceId = options.spaceId ?? DEFAULT_SPACE_ID;
  const base = createDefaultBrowserState(spaceId);
  const collected = collectLegacyBrowserTabs(persistedWorkspaceState, { spaceId, now: options.now });
  const tabs: Record<string, BrowserStoreTab> = {};
  for (const tab of collected.tabs) tabs[tab.browserId] = tab;
  return { ...base, tabs, splitAttachments: collected.splitAttachments };
}

export type BrowserStoreMigrationOptions = {
  persistedWorkspaceState?: unknown;
  store?: BrowserStore;
  storage?: Storage | null;
  now?: number;
};

/**
 * One-shot migration of persisted worktree browser tabs into the global store, guarded by
 * `ferryx.browser.store.migrated:v1`. Returns true only on the call that applied something, so a
 * second call is a no-op and the store keeps exactly the state the first call produced.
 */
export function runBrowserStoreMigrationOnce(options: BrowserStoreMigrationOptions = {}): boolean {
  const store = options.store ?? browserStore;
  const storage = options.storage === undefined ? defaultStorage() : options.storage;
  try {
    if (storage?.getItem(BROWSER_STORE_MIGRATION_KEY) === "1") return false;
  } catch {
    // Unreadable storage: fall through and migrate in memory.
  }
  if (options.persistedWorkspaceState === undefined || options.persistedWorkspaceState === null) return false;

  const collected = collectLegacyBrowserTabs(options.persistedWorkspaceState, {
    spaceId: store.getState().activeSpaceId,
    now: options.now,
  });
  if (collected.tabs.length === 0 && Object.keys(collected.splitAttachments).length === 0) return false;

  // Batch all migrated tabs and split attachments into a single store commit so startup
  // migration persists once (O(N)) instead of N + 1 full-store localStorage writes.
  store.setState((prev) => {
    let tabsChanged = false;
    const nextTabs: Record<string, BrowserStoreTab> = { ...prev.tabs };
    const defaultSpaceId = prev.activeSpaceId;
    for (const input of collected.tabs) {
      const rawBrowserId = input.browserId?.trim();
      if (!rawBrowserId) continue;
      const resolvedKey = resolveTabKeyFromState(prev, rawBrowserId) ?? rawBrowserId;
      const existing = nextTabs[resolvedKey];
      const spaceId = input.spaceId ?? existing?.spaceId ?? defaultSpaceId;
      if (!prev.spaces[spaceId]) continue;
      const section = input.section ?? existing?.section ?? "today";
      const resolvedPrivate = input.private ?? existing?.private ?? isPrivateBrowserProfileId(input.profileId ?? prev.spaces[spaceId].profileId);
      const tab: BrowserStoreTab = {
        browserId: resolvedKey,
        ...(prev.registryMode === "registry" && !resolvedPrivate ? { tabId: existing?.tabId ?? resolvedKey } : {}),
        ...(existing?.liveBrowserId ? { liveBrowserId: existing.liveBrowserId } : {}),
        ...(existing?.state ? { state: existing.state } : prev.registryMode === "registry" ? { state: input.suspended ? "asleep" : "live" } : {}),
        ...(existing?.instanceOwner ? { instanceOwner: existing.instanceOwner } : {}),
        spaceId,
        section,
        url: input.url ?? existing?.url ?? "about:blank",
        title: input.title ?? existing?.title ?? "",
        order: input.order ?? existing?.order ?? 0,
        ...(existing?.rank ? { rank: existing.rank } : {}),
        ...(existing?.originMachineId ? { originMachineId: existing.originMachineId } : {}),
        ...(existing?.originWorkspaceKey ? { originWorkspaceKey: existing.originWorkspaceKey } : {}),
        ...(existing?.pageState ? { pageState: existing.pageState } : {}),
        lastActiveAt: input.lastActiveAt ?? existing?.lastActiveAt ?? (options.now ?? Date.now()),
        private: resolvedPrivate,
        agentControlled: input.agentControlled ?? existing?.agentControlled ?? false,
        suspended: input.suspended ?? existing?.suspended ?? false,
        profileId: input.profileId ?? existing?.profileId ?? prev.spaces[spaceId].profileId,
      };
      const faviconUrl = input.faviconUrl ?? existing?.faviconUrl;
      if (faviconUrl) tab.faviconUrl = faviconUrl;
      const worktreeTag = input.worktreeTag ?? existing?.worktreeTag;
      if (worktreeTag) tab.worktreeTag = worktreeTag;
      const engine = input.engine ?? existing?.engine;
      if (engine) tab.engine = engine;
      if (existing && typeof existing.loading === "boolean") tab.loading = existing.loading;
      if (existing && typeof existing.canGoBack === "boolean") tab.canGoBack = existing.canGoBack;
      if (existing && typeof existing.canGoForward === "boolean") tab.canGoForward = existing.canGoForward;
      if (existing?.hydrationError) tab.hydrationError = existing.hydrationError;
      if (existing?.remotelyClosed) tab.remotelyClosed = existing.remotelyClosed;
      if (existing && typeof existing.playingMedia === "boolean") tab.playingMedia = existing.playingMedia;
      if (existing && typeof existing.hasUnsavedInput === "boolean" && tab.url === existing.url) {
        tab.hasUnsavedInput = existing.hasUnsavedInput;
      }
      if (existing?.pendingRemoteNavigation && tab.url !== existing.pendingRemoteNavigation.url) {
        tab.pendingRemoteNavigation = existing.pendingRemoteNavigation;
      }
      if (existing?.dismissedRemoteNavigationUrl && tab.url !== existing.dismissedRemoteNavigationUrl) {
        tab.dismissedRemoteNavigationUrl = existing.dismissedRemoteNavigationUrl;
      }
      nextTabs[resolvedKey] = tab;
      tabsChanged = true;
    }

    let splitsChanged = false;
    const nextSplitAttachments: Record<string, BrowserSplitAttachment> = { ...prev.splitAttachments };
    const candidateForResolve = tabsChanged ? { ...prev, tabs: nextTabs } : prev;
    for (const [browserId, attachment] of Object.entries(collected.splitAttachments)) {
      const tabKey = resolveTabKeyFromState(candidateForResolve, browserId);
      if (!tabKey) continue;
      nextSplitAttachments[tabKey] = {
        workspaceId: attachment.workspaceId,
        tabId: attachment.tabId,
        leafId: attachment.leafId,
      };
      splitsChanged = true;
    }

    if (!tabsChanged && !splitsChanged) return prev;
    return {
      ...prev,
      ...(tabsChanged ? { tabs: nextTabs } : {}),
      ...(splitsChanged ? { splitAttachments: nextSplitAttachments } : {}),
    };
  });
  try {
    storage?.setItem(BROWSER_STORE_MIGRATION_KEY, "1");
  } catch {
    // Without the guard the migration still ran; a later call is harmless (upserts are keyed).
  }
  return true;
}
