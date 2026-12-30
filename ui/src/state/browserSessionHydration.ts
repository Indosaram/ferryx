import { useEffect, useRef } from "react";

import {
  isNavigableBrowserUrl,
  loadBrowserSettings,
} from "../lib/browserSettings";
import {
  getBrowserAgentOverview,
  isLiveBrowserAgentController,
  onBrowserAgentApprovals,
  type BrowserAgentOverview,
} from "../lib/browserAgent";
import { getBrowserScroll, recordBrowserScroll, type BrowserScrollPosition } from "../lib/browserHistory";
import { extractRegistryErrorCode, startBrowserRegistryBridge } from "../lib/browserRegistry";
import { browserTabNavigation } from "../lib/browserTabNavigation";
import {
  closeBrowser,
  ensureBrowser,
  extractBrowserErrorCode,
  listBrowsers,
  onBrowserSessionResumed,
  onBrowserStateChanged,
  resolveCreateRequest,
  setBrowserPageScroll,
  setBrowserZoom,
  setSuspendedBrowsers,
  type BrowserStateChangedPayload,
  type SuspendedBrowser,
} from "../lib/browserTauri";
import { isPrivateBrowserProfileId, readScrollPosition } from "../lib/sessionPersistence";
import { isForeignLocalhostTab, sanitizePageState, shouldApplyPageState } from "../lib/syncedTabBehavior";
import type { BrowserPaneState, BrowserState, BrowserTab, CreateBrowserRequest, LayoutState } from "../lib/types";
import type { UnlistenFn } from "@tauri-apps/api/event";
import {
  browserStore,
  runBrowserStoreMigrationOnce,
  type BrowserStore,
  type BrowserStoreTab,
} from "./browserStore";
import { markBrowserSessionFailure, recoverBrowserSession } from "./browserSessionFailures";
import type { WorkspaceState } from "./workspaceStore";

export const BROWSER_SCROLL_RESTORED_EVENT = "ferryx:browser-scroll-restored";

type PendingScrollRestore = {
  scrollX: number;
  scrollY: number;
  forUrl: string;
};

const pendingBrowserScrollRestores = new Map<string, PendingScrollRestore>();

export function registerPendingBrowserScrollRestore(
  browserId: string,
  scrollX: number,
  scrollY: number,
  forUrl: string,
): void {
  if (!browserId || !forUrl) return;
  pendingBrowserScrollRestores.set(browserId, { scrollX, scrollY, forUrl });
}

export function takePendingBrowserScrollRestore(
  browserId: string,
  loadedUrl: string,
): { scrollX: number; scrollY: number } | null {
  const pending = pendingBrowserScrollRestores.get(browserId);
  if (!pending) return null;
  pendingBrowserScrollRestores.delete(browserId);
  if (pending.forUrl !== loadedUrl) return null;
  return { scrollX: pending.scrollX, scrollY: pending.scrollY };
}

export type { BrowserScrollPosition };

export type BrowserRestoreTarget = {
  browserId: string;
  url: string;
  profileId?: string;
  zoomFactor?: number;
  worktreePath?: string;
  scrollPosition?: BrowserScrollPosition;
  scrollX?: number;
  scrollY?: number;
};

// Double-restore guard: global in-flight tracking prevents concurrent or re-entrant
// hydration runs from spawning duplicate webviews for the same session.
const inFlightHydrations = new Map<string, Promise<void>>();

// One `ensureBrowser` per browserId at a time, whichever path asks (layout restore, store restore
// or a pane being shown): two concurrent creates of the same id make the host refuse the second.
const sessionTasks = new Map<string, Promise<BrowserState>>();
// A pending Unload (close) per browserId; a restore waits for it so it can never be undone by a
// create that races the close.
const sessionTransitions = new Map<string, Promise<void>>();
// One restore per deferred layout browser, so its history/scroll work runs once per show.
const deferredRestoreTasks = new Map<string, Promise<void>>();
// Sessions this frontend created or confirmed: launch suspension must never mark one of them.
const ensuredSessionIds = new Set<string>();

function ensureSessionOnce(request: CreateBrowserRequest & { browserId: string }): Promise<BrowserState> {
  const existing = sessionTasks.get(request.browserId);
  if (existing) return existing;
  const task = ensureBrowser(request)
    .then((browserState) => {
      ensuredSessionIds.add(request.browserId);
      return browserState;
    })
    .finally(() => sessionTasks.delete(request.browserId));
  sessionTasks.set(request.browserId, task);
  return task;
}

/** A restored layout browser that is not on screen yet: its webview is created on first show. */
type DeferredLayoutRestore = {
  workspaceId: string;
  target: BrowserRestoreTarget;
  hydratedKeys: Set<string>;
  key: string;
};

const deferredLayoutRestores = new Map<string, DeferredLayoutRestore>();
let deferredLayoutRevision = 0;
// Told when the set of deferred layout browsers changes (they are reported to the host).
const deferredRestoreListeners = new Set<() => void>();

function setDeferredLayoutRestore(browserId: string, deferred: DeferredLayoutRestore): void {
  deferredLayoutRestores.set(browserId, deferred);
  deferredLayoutRevision += 1;
  for (const listener of deferredRestoreListeners) listener();
}

function dropDeferredLayoutRestore(browserId: string): void {
  if (!deferredLayoutRestores.delete(browserId)) return;
  deferredLayoutRevision += 1;
  for (const listener of deferredRestoreListeners) listener();
}

/** Layout tabs on screen: the active tab of every tab group (one group when there are none). */
export function visibleLayoutTabIds(layout: LayoutState): Set<string> {
  const ids = new Set<string>();
  if (layout.activeTabId) ids.add(layout.activeTabId);
  for (const group of Object.values(layout.tabGroups ?? {})) {
    if (group.activeTabId) ids.add(group.activeTabId);
  }
  return ids;
}

function visibleLayoutBrowserIds(layout: LayoutState): Set<string> {
  const ids = new Set<string>();
  for (const tabId of visibleLayoutTabIds(layout)) {
    const tab = layout.tabs.find((candidate) => candidate.id === tabId);
    if (tab?.kind === "browser" && tab.browserId) ids.add(tab.browserId);
    for (const content of Object.values(layout.layoutsByTabId[tabId]?.contentsByLeafId ?? {})) {
      if (content.kind === "browser" && content.browser?.browserId) ids.add(content.browser.browserId);
    }
  }
  return ids;
}

/** A restored session now exists, so a store row marked unloaded at launch is live again. */
function clearLaunchSuspension(store: BrowserStore, browserId: string): void {
  if (store.getState().tabs[browserId]?.suspended) store.setSuspended(browserId, false);
}

function addTarget(
  targets: Map<string, BrowserRestoreTarget>,
  target: BrowserRestoreTarget,
  knownWorktreePaths?: Set<string>,
) {
  if (!target.browserId || targets.has(target.browserId)) return;

  // Private-profile tabs must be excluded from restore (privacy policy)
  if (isPrivateBrowserProfileId(target.profileId)) return;

  // Stale state: skip invalid or unnavigable URLs without breaking the rest of restore
  if (!isNavigableBrowserUrl(target.url)) return;

  // Stale state: skip tabs whose worktree no longer exists on disk
  if (
    target.worktreePath &&
    knownWorktreePaths &&
    knownWorktreePaths.size > 0 &&
    !knownWorktreePaths.has(target.worktreePath)
  ) {
    return;
  }

  targets.set(target.browserId, target);
}

function targetFromTab(tab: BrowserTab, defaultWorktreePath?: string): BrowserRestoreTarget {
  const scrollPosition: BrowserScrollPosition | undefined =
    readScrollPosition(tab) ?? getBrowserScroll(tab.browserId, tab.url) ?? undefined;

  return {
    browserId: tab.browserId,
    url: tab.url || "about:blank",
    profileId: tab.profileId,
    zoomFactor: tab.zoomFactor,
    worktreePath: tab.worktreePath || defaultWorktreePath,
    scrollPosition,
    scrollX: scrollPosition?.x,
    scrollY: scrollPosition?.y,
  };
}

function targetFromPane(browser: BrowserPaneState, defaultWorktreePath?: string): BrowserRestoreTarget {
  const scrollPosition: BrowserScrollPosition | undefined =
    readScrollPosition(browser) ?? getBrowserScroll(browser.browserId, browser.url) ?? undefined;

  return {
    browserId: browser.browserId,
    url: browser.url || "about:blank",
    profileId: browser.profileId,
    zoomFactor: browser.zoomFactor,
    worktreePath: browser.worktreePath || defaultWorktreePath,
    scrollPosition,
    scrollX: scrollPosition?.x,
    scrollY: scrollPosition?.y,
  };
}

function collectLayoutBrowsers(
  layout: LayoutState,
  targets: Map<string, BrowserRestoreTarget>,
  defaultWorktreePath?: string,
  knownWorktreePaths?: Set<string>,
) {
  for (const tab of layout.tabs) {
    if (tab.kind === "browser") {
      addTarget(targets, targetFromTab(tab, defaultWorktreePath), knownWorktreePaths);
    }
  }
  for (const tabLayout of Object.values(layout.layoutsByTabId)) {
    for (const content of Object.values(tabLayout.contentsByLeafId ?? {})) {
      if (content.kind === "browser" && content.browser) {
        addTarget(targets, targetFromPane(content.browser, defaultWorktreePath), knownWorktreePaths);
      }
    }
  }
}

export function collectBrowserRestoreTargets(
  state: WorkspaceState,
  filterWorktreePath?: string | null,
): BrowserRestoreTarget[] {
  const targets = new Map<string, BrowserRestoreTarget>();
  const knownWorktreePaths = new Set((state.worktrees ?? []).map((wt) => wt.path));

  if (filterWorktreePath !== undefined) {
    const activePath = state.activeWorktreePath ?? null;
    const requestedPath = filterWorktreePath ?? null;

    if (requestedPath === activePath) {
      collectLayoutBrowsers(state.layout, targets, state.activeWorktreePath ?? undefined, knownWorktreePaths);
    } else if (filterWorktreePath && state.worktreeLayouts?.[filterWorktreePath]) {
      collectLayoutBrowsers(state.worktreeLayouts[filterWorktreePath], targets, filterWorktreePath, knownWorktreePaths);
    }

    return [...targets.values()].filter((target) => {
      const targetPath = target.worktreePath ?? null;
      return targetPath === requestedPath;
    });
  }

  // Restore across layouts, keeping worktree partitioning intact
  collectLayoutBrowsers(state.layout, targets, state.activeWorktreePath ?? undefined, knownWorktreePaths);
  for (const [wtPath, layout] of Object.entries(state.worktreeLayouts ?? {})) {
    if (layout) {
      collectLayoutBrowsers(layout, targets, wtPath, knownWorktreePaths);
    }
  }
  return [...targets.values()];
}

export async function hydrateRestoredBrowserSessions(
  state: WorkspaceState,
  workspaceId: string,
  hydratedKeys: Set<string> = new Set<string>(),
  worktreePath?: string | null,
): Promise<void> {
  const settings = loadBrowserSettings();
  if (!settings.restoreTabsOnLaunch) return;

  // A deferred browser whose tab left every layout of this workspace is gone, not waiting.
  const restorable = new Set(collectBrowserRestoreTargets(state).map((target) => target.browserId));
  for (const [browserId, deferred] of deferredLayoutRestores) {
    if (deferred.workspaceId === workspaceId && !restorable.has(browserId)) dropDeferredLayoutRestore(browserId);
  }

  const targets = collectBrowserRestoreTargets(state, worktreePath);
  const visibleIds = (worktreePath ?? null) === (state.activeWorktreePath ?? null) || worktreePath === undefined
    ? visibleLayoutBrowserIds(state.layout)
    : new Set<string>();
  const tasks: Promise<void>[] = [];

  for (const target of targets) {
    // Private-profile tabs must be excluded from restore (privacy policy)
    if (isPrivateBrowserProfileId(target.profileId)) continue;

    const key = `${workspaceId}:${target.worktreePath ?? "default"}:${target.browserId}`;

    // Double-restore guard: check if already hydrated in this session
    if (hydratedKeys.has(key)) continue;

    // Check if another concurrent hydration is already executing for this tab
    const existingPromise = inFlightHydrations.get(key);
    if (existingPromise) {
      tasks.push(existingPromise);
      continue;
    }

    // Only a browser on screen gets its webview at launch; the rest wait for their first show.
    if (!visibleIds.has(target.browserId)) {
      setDeferredLayoutRestore(target.browserId, { workspaceId, target, hydratedKeys, key });
      continue;
    }

    hydratedKeys.add(key);

    const task = restoreLayoutTarget(workspaceId, target)
      .catch((error: unknown) => {
        hydratedKeys.delete(key);
        throw error;
      })
      .finally(() => {
        inFlightHydrations.delete(key);
      });

    inFlightHydrations.set(key, task);
    tasks.push(task);
  }

  await Promise.all(tasks);
}

function restoreLayoutTarget(workspaceId: string, target: BrowserRestoreTarget): Promise<void> {
  dropDeferredLayoutRestore(target.browserId);
  return ensureSessionOnce({
    browserId: target.browserId,
    workspaceId,
    worktreePath: target.worktreePath,
    url: target.url,
    profile: target.profileId,
    zoomFactor: target.zoomFactor,
    visible: false,
  })
      .then((browserState) => {
        clearLaunchSuspension(browserStore, target.browserId);
        // The engine starts with an empty history, so the tab's saved back/forward stack
        // takes over; a tab that survived in the host keeps its engine history.
        browserTabNavigation.restore(
          target.browserId,
          target.url,
          Boolean(browserState?.canGoBack || browserState?.canGoForward),
        );
        // Restore scroll position if previously recorded or present in history
        const effectiveScroll = target.scrollPosition ?? (
          typeof target.scrollX === "number" || typeof target.scrollY === "number"
            ? { x: target.scrollX ?? 0, y: target.scrollY ?? 0 }
            : getBrowserScroll(target.browserId, target.url)
        );
        if (effectiveScroll) {
          recordBrowserScroll(target.browserId, target.url, effectiveScroll);
          if (typeof window !== "undefined") {
            window.dispatchEvent(
              new CustomEvent(BROWSER_SCROLL_RESTORED_EVENT, {
                detail: {
                  browserId: target.browserId,
                  url: target.url,
                  scrollPosition: effectiveScroll,
                  scrollX: effectiveScroll.x,
                  scrollY: effectiveScroll.y,
                },
              }),
            );
          }
        }
      });
}

/**
 * The create of this browser's session that is still in flight (a launch restore, or a first
 * show), if any. A host call made meanwhile answers BROWSER_NOT_FOUND for a session that is
 * about to exist; the caller waits for this and asks again.
 */
export function browserSessionOpening(browserId: string): Promise<unknown> | undefined {
  return sessionTasks.get(browserId);
}

/**
 * Whether showing this browser has to create its webview first: a restored layout browser that
 * was off screen at launch, a store tab with no session (`suspended`), or one being unloaded.
 */
export function browserSessionPendingOnShow(browserId: string, store: BrowserStore = browserStore): boolean {
  const state = store.getState();
  const tab = state.tabs[browserId];
  if (isForeignLocalhostTab(tab, state.localMachineId)) return false;
  return (
    sessionTransitions.has(browserId) ||
    deferredLayoutRestores.has(browserId) ||
    tab?.suspended === true ||
    tab?.state === "asleep"
  );
}

/**
 * Creates the webview of a browser that is being shown for the first time since launch, on its own
 * browserId so its URL, history and profile carry over. Resolves at once when it already has one.
 */
export async function ensureBrowserSessionOnShow(browserId: string, store: BrowserStore = browserStore): Promise<void> {
  const transition = sessionTransitions.get(browserId);
  // A failed close rolls the tab back to live, which the checks below then see.
  if (transition) await transition.catch(() => undefined);
  const running = deferredRestoreTasks.get(browserId);
  if (running) return running;
  const deferred = deferredLayoutRestores.get(browserId);
  if (deferred) {
    // Removed before any await, so a concurrent show joins this task instead of starting another.
    dropDeferredLayoutRestore(browserId);
    deferred.hydratedKeys.add(deferred.key);
    const task = restoreLayoutTarget(deferred.workspaceId, deferred.target)
      .then(
        () => clearLaunchSuspension(store, browserId),
        (error: unknown) => {
          deferred.hydratedKeys.delete(deferred.key);
          setDeferredLayoutRestore(browserId, deferred);
          markBrowserSessionFailure(store, browserId, extractBrowserErrorCode(error));
          throw error;
        },
      )
      .finally(() => deferredRestoreTasks.delete(browserId));
    deferredRestoreTasks.set(browserId, task);
    return task;
  }
  const storeState = store.getState();
  const tab = storeState.tabs[browserId];
  // Foreign localhost tabs belong to `originMachineId` (live view / "Only on <machine>")
  // and must never open a broken local session on this machine.
  if (isForeignLocalhostTab(tab, storeState.localMachineId)) return;
  // A row with no session: unloaded, asleep synced tab, suspended at launch, or failed.
  // `ensureBrowser` adopts a failed session that still lives in the host, which refuses to create an id it has.
  if (!tab || !(tab.suspended || tab.state === "asleep" || tab.hydrationError)) return;
  const prePageState = shouldApplyPageState(tab.pageState, tab.url)
    ? sanitizePageState(tab.pageState)
    : null;
  let browserState = null as BrowserState | null;
  try {
    // A failure the host reports while this open is still answering outlives it.
    await recoverBrowserSession(store, browserId, async () => {
      const opened = await ensureSessionOnce({
        browserId,
        url: tab.url,
        ...(tab.worktreeTag ? { workspaceId: tab.worktreeTag.workspaceId, worktreePath: tab.worktreeTag.worktreePath } : {}),
        ...(tab.profileId ? { profile: tab.profileId } : {}),
        ...(prePageState ? { zoomFactor: prePageState.zoom } : {}),
        visible: false,
      });
      browserState = opened;
      return opened;
    });
  } catch (error) {
    // Structured IPC code only: the message wording is not part of the contract.
    markBrowserSessionFailure(store, browserId, extractBrowserErrorCode(error));
    throw error;
  }
  if (!store.getState().tabs[browserId]?.hydrationError) {
    applyHydratedSession(store, browserId, browserState);
    const loadedUrl = browserState?.url?.trim() || tab.url;
    const restoredPageState = shouldApplyPageState(tab.pageState, loadedUrl)
      ? sanitizePageState(tab.pageState)
      : null;
    if (restoredPageState) {
      const scrollPosition: BrowserScrollPosition = {
        x: restoredPageState.scrollX,
        y: restoredPageState.scrollY,
      };
      recordBrowserScroll(browserId, loadedUrl, scrollPosition);
      registerPendingBrowserScrollRestore(
        browserId,
        scrollPosition.x,
        scrollPosition.y,
        loadedUrl,
      );
      void setBrowserPageScroll(browserId, scrollPosition.x, scrollPosition.y, loadedUrl).catch(
        () => undefined,
      );
      if (typeof window !== "undefined") {
        window.dispatchEvent(
          new CustomEvent(BROWSER_SCROLL_RESTORED_EVENT, {
            detail: {
              browserId,
              url: loadedUrl,
              scrollPosition,
              scrollX: scrollPosition.x,
              scrollY: scrollPosition.y,
              zoom: restoredPageState.zoom,
            },
          }),
        );
      }
      if (
        browserState
        && typeof browserState.zoomFactor === "number"
        && Math.abs(browserState.zoomFactor - restoredPageState.zoom) > 0.001
      ) {
        void setBrowserZoom(browserId, restoredPageState.zoom).catch(() => undefined);
      }
    }
  }
}

/**
 * Unloads a tab: it is marked suspended (which releases its surface) and its session is closed.
 * A failed close puts the tab back as live. Concurrent calls share one close.
 */
export function suspendBrowserSession(browserId: string, store: BrowserStore = browserStore): Promise<void> {
  const existing = sessionTransitions.get(browserId);
  if (existing) return existing;
  const tab = store.getState().tabs[browserId];
  if (!tab || tab.suspended) return Promise.resolve();
  store.setSuspended(browserId, true);
  const task = closeBrowser(browserId)
    .then(() => {
      ensuredSessionIds.delete(browserId);
    })
    .catch((error: unknown) => {
      store.setSuspended(browserId, false);
      throw error;
    })
    .finally(() => sessionTransitions.delete(browserId));
  sessionTransitions.set(browserId, task);
  return task;
}

export function useBrowserSessionHydration(
  state: WorkspaceState,
  workspaceId: string,
  activeWorktreePath?: string | null,
) {
  const hydratedKeysRef = useRef(new Set<string>());

  useEffect(() => {
    let disposed = false;
    void hydrateRestoredBrowserSessions(
      state,
      workspaceId,
      hydratedKeysRef.current,
      activeWorktreePath ?? state.activeWorktreePath,
    ).catch((error: unknown) => {
      if (!disposed) console.warn("Browser session restore failed:", error);
    });
    return () => {
      disposed = true;
    };
  }, [state.layout, state.worktreeLayouts, state.worktrees, workspaceId, activeWorktreePath, state.activeWorktreePath]);
}

/** Launch suspension already ran for these tabs in this session (survives React remounts). */
const hydratedGlobalBrowserIds = new Set<string>();

export type HydrateGlobalBrowserStoreOptions = {
  /** Legacy persisted workspace session, migrated into the store before the first hydration. */
  persistedWorkspaceState?: unknown;
  storage?: Storage | null;
  now?: number;
};

export type GlobalHydrationResult = {
  /** Restored tabs with no live session: their webview is created when they are first shown. */
  suspended: string[];
  /** Tabs whose session is still alive in the host (only the UI reloaded), left as they are. */
  live: string[];
};

function applyHydratedSession(store: BrowserStore, browserId: string, browserState: BrowserState | null): void {
  const url = browserState?.url?.trim();
  const title = browserState?.title?.trim();
  const engine = browserState?.engine;
  store.setState((prev) => {
    const current = prev.tabs[browserId];
    if (!current) return prev;
    const next: BrowserStoreTab = { ...current };
    if (url) next.url = url;
    if (title) next.title = title;
    if (engine) next.engine = engine;
    // A tab saved without its profile (before tabs recorded it) keeps the one it opened in now,
    // so a later change of the default profile cannot move it to another cookie jar. A recorded
    // profile is never replaced: the host may have opened the tab elsewhere only for this run.
    if (!current.profileId && browserState?.profileId) next.profileId = browserState.profileId;
    delete next.hydrationError;
    const unchanged =
      next.url === current.url &&
      next.title === current.title &&
      next.engine === current.engine &&
      next.profileId === current.profileId &&
      current.hydrationError === undefined;
    return unchanged ? prev : { ...prev, tabs: { ...prev.tabs, [browserId]: next } };
  });
}

/**
 * Startup hydration of the global store: migrates legacy tabs once, then marks every restored tab
 * without a live host session as suspended. No webview is created here: the tab keeps its URL,
 * history and profile, and its session is created on the same browserId the first time it is shown
 * (`ensureBrowserSessionOnShow`). Space selection is kept, so the active tab stays active.
 */
export async function hydrateGlobalBrowserStore(
  store: BrowserStore = browserStore,
  options: HydrateGlobalBrowserStoreOptions = {},
): Promise<GlobalHydrationResult> {
  const result: GlobalHydrationResult = { suspended: [], live: [] };

  if (options.persistedWorkspaceState !== undefined && options.persistedWorkspaceState !== null) {
    runBrowserStoreMigrationOnce({
      persistedWorkspaceState: options.persistedWorkspaceState,
      store,
      storage: options.storage,
      now: options.now,
    });
  }

  const settings = loadBrowserSettings();
  if (!settings.restoreTabsOnLaunch) return result;

  const pending = Object.keys(store.getState().tabs).filter((browserId) => !hydratedGlobalBrowserIds.has(browserId));
  if (pending.length === 0) return result;
  for (const browserId of pending) hydratedGlobalBrowserIds.add(browserId);

  // A host without the browser bridge (web, remote) has no live sessions to keep.
  const liveIds = new Set(
    await listBrowsers().then(
      (sessions) => (Array.isArray(sessions) ? sessions.map((session) => session.browserId) : []),
      () => [],
    ),
  );

  store.setState((prev) => {
    let tabs: Record<string, BrowserStoreTab> | null = null;
    for (const browserId of pending) {
      const tab = prev.tabs[browserId];
      if (!tab) continue;
      if (liveIds.has(browserId) || ensuredSessionIds.has(browserId) || sessionTasks.has(browserId)) {
        result.live.push(browserId);
        continue;
      }
      // Private tabs are never persisted, so none can be restored here.
      if (tab.private || tab.suspended) continue;
      tabs ??= { ...prev.tabs };
      tabs[browserId] = { ...tab, suspended: true };
      result.suspended.push(browserId);
    }
    return tabs ? { ...prev, tabs } : prev;
  });
  return result;
}

/**
 * The tabs this UI holds without a session: store rows marked suspended (restored at launch or
 * unloaded) and layout browsers whose webview waits for their first show. Private tabs are never
 * restored, so they are never offered.
 */
function suspendedBrowsers(store: BrowserStore): SuspendedBrowser[] {
  const tabs = new Map<string, SuspendedBrowser>();
  for (const tab of Object.values(store.getState().tabs)) {
    if (!tab.suspended || tab.private || isPrivateBrowserProfileId(tab.profileId)) continue;
    tabs.set(tab.browserId, {
      browserId: tab.browserId,
      url: tab.url,
      visible: false,
      ...(tab.title ? { title: tab.title } : {}),
      ...(tab.worktreeTag ? { workspaceId: tab.worktreeTag.workspaceId, worktreePath: tab.worktreeTag.worktreePath } : {}),
      ...(tab.profileId ? { profile: tab.profileId } : {}),
    });
  }
  for (const { workspaceId, target } of deferredLayoutRestores.values()) {
    if (tabs.has(target.browserId)) continue;
    tabs.set(target.browserId, {
      browserId: target.browserId,
      url: target.url,
      workspaceId,
      visible: false,
      ...(target.worktreePath ? { worktreePath: target.worktreePath } : {}),
      ...(target.profileId ? { profile: target.profileId } : {}),
      ...(typeof target.zoomFactor === "number" ? { zoomFactor: target.zoomFactor } : {}),
    });
  }
  return [...tabs.values()];
}

let suspendedReport: Promise<void> | null = null;
let suspendedReportStale = false;
let suspendedReportStore: BrowserStore = browserStore;
let reportedSuspended: string | null = null;
let lastSuspendedStore: BrowserStore | null = null;
let lastSuspendedTabsSnapshot: Readonly<Record<string, BrowserStoreTab>> | null = null;
let lastSuspendedDeferredRevision = -1;

function suspendedTabFieldsDiffer(prev: BrowserStoreTab, next: BrowserStoreTab): boolean {
  return (
    Boolean(prev.suspended) !== Boolean(next.suspended) ||
    Boolean(prev.private) !== Boolean(next.private) ||
    prev.profileId !== next.profileId ||
    prev.url !== next.url ||
    prev.title !== next.title ||
    prev.worktreeTag?.workspaceId !== next.worktreeTag?.workspaceId ||
    prev.worktreeTag?.worktreePath !== next.worktreeTag?.worktreePath
  );
}

function hasSuspendedTabsChanged(
  prevTabs: Readonly<Record<string, BrowserStoreTab>>,
  nextTabs: Readonly<Record<string, BrowserStoreTab>>,
): boolean {
  if (prevTabs === nextTabs) return false;
  let nextCount = 0;
  for (const id in nextTabs) {
    nextCount += 1;
    const nextTab = nextTabs[id];
    const prevTab = prevTabs[id];
    if (nextTab === prevTab) continue;
    if (!prevTab) {
      if (nextTab.suspended && !nextTab.private && !isPrivateBrowserProfileId(nextTab.profileId)) return true;
      continue;
    }
    if (!prevTab.suspended && !nextTab.suspended) continue;
    if (suspendedTabFieldsDiffer(prevTab, nextTab)) return true;
  }
  if (Object.keys(prevTabs).length !== nextCount) {
    for (const id in prevTabs) {
      const prevTab = prevTabs[id];
      if (!(id in nextTabs) && prevTab.suspended && !prevTab.private && !isPrivateBrowserProfileId(prevTab.profileId)) {
        return true;
      }
    }
  }
  return false;
}

/**
 * Tells the host which tabs have no session, with the create each would get on its first show,
 * so `ferryx browser list` shows them and a controller's lease can bring one back. One report
 * is in flight at a time; a change meanwhile is sent right after it, and an unchanged set is
 * not sent again.
 */
export function reportSuspendedBrowsers(store: BrowserStore = browserStore): Promise<void> {
  const currentTabs = store.getState().tabs;
  if (
    suspendedReport === null &&
    reportedSuspended !== null &&
    lastSuspendedStore === store &&
    lastSuspendedDeferredRevision === deferredLayoutRevision &&
    lastSuspendedTabsSnapshot !== null &&
    !hasSuspendedTabsChanged(lastSuspendedTabsSnapshot, currentTabs)
  ) {
    lastSuspendedTabsSnapshot = currentTabs;
    return Promise.resolve();
  }
  suspendedReportStale = true;
  suspendedReportStore = store;
  suspendedReport ??= sendSuspendedReports();
  return suspendedReport;
}

async function sendSuspendedReports(): Promise<void> {
  // Yields first, so the caller has stored this task before the `finally` below clears it.
  await Promise.resolve();
  try {
    while (suspendedReportStale) {
      suspendedReportStale = false;
      const store = suspendedReportStore;
      const state = store.getState();
      const deferredRev = deferredLayoutRevision;
      if (
        reportedSuspended !== null &&
        lastSuspendedStore === store &&
        lastSuspendedDeferredRevision === deferredRev &&
        lastSuspendedTabsSnapshot !== null &&
        !hasSuspendedTabsChanged(lastSuspendedTabsSnapshot, state.tabs)
      ) {
        lastSuspendedTabsSnapshot = state.tabs;
        continue;
      }
      const tabs = suspendedBrowsers(store);
      const report = JSON.stringify(tabs);
      lastSuspendedStore = store;
      lastSuspendedTabsSnapshot = state.tabs;
      lastSuspendedDeferredRevision = deferredRev;
      if (report === reportedSuspended) continue;
      const settings = loadBrowserSettings();
      const context = { settings, state };
      await setSuspendedBrowsers(await Promise.all(tabs.map((tab) => resolveCreateRequest(tab, context))));
      reportedSuspended = report;
    }
  } finally {
    // Cleared in the same step that saw no newer change, so a change after it starts a new task.
    suspendedReport = null;
  }
}

/** `browser_state_changed` as the store consumes it: the payload plus the fields the toolbar needs. */
export type BrowserLiveStatePayload = BrowserStateChangedPayload & {
  canGoBack?: boolean;
  canGoForward?: boolean;
  faviconUrl?: string | null;
};

function mergeLiveTabState(tab: BrowserStoreTab, payload: BrowserLiveStatePayload): BrowserStoreTab | null {
  const next: BrowserStoreTab = { ...tab };
  const url = payload.url?.trim();
  if (url) next.url = url;
  // WKWebView reports an empty title while a document commits; keep the last real one.
  const title = payload.title?.trim();
  if (title) next.title = title;
  if (payload.engine) next.engine = payload.engine;
  if (typeof payload.loading === "boolean") next.loading = payload.loading;
  if (typeof payload.canGoBack === "boolean") next.canGoBack = payload.canGoBack;
  if (typeof payload.canGoForward === "boolean") next.canGoForward = payload.canGoForward;
  const faviconUrl = payload.faviconUrl?.trim();
  if (faviconUrl) next.faviconUrl = faviconUrl;

  const unchanged =
    next.url === tab.url &&
    next.title === tab.title &&
    next.engine === tab.engine &&
    next.loading === tab.loading &&
    next.canGoBack === tab.canGoBack &&
    next.canGoForward === tab.canGoForward &&
    next.faviconUrl === tab.faviconUrl;
  return unchanged ? null : next;
}

/**
 * Applies one host state change to whichever store tab owns that `browserId`, background or
 * foreground. Returns false for a browser the store does not know, so a CLI-created session can
 * never inject a tab into the sidebar.
 */
export function applyBrowserStateChangedToStore(
  store: BrowserStore,
  payload: BrowserLiveStatePayload,
): boolean {
  if (!payload?.browserId) return false;
  if (!store.getState().tabs[payload.browserId]) return false;
  let applied = false;
  store.setState((prev) => {
    const current = prev.tabs[payload.browserId];
    if (!current) return prev;
    const next = mergeLiveTabState(current, payload);
    if (!next) return prev;
    applied = true;
    return { ...prev, tabs: { ...prev.tabs, [payload.browserId]: next } };
  });
  return applied;
}

function originOf(url: string): string | null {
  try {
    const parsed = new URL(url.trim());
    if (parsed.protocol !== "http:" && parsed.protocol !== "https:") return null;
    return parsed.origin;
  } catch {
    return null;
  }
}

/**
 * Refreshes `agentControlled` on every tab from the agent authority: a tab is agent controlled
 * while a controller holds its lease (it acted on it moments ago) or while a live controller - one
 * whose process is connected - holds a grant on its origin. A controller that exited is neither,
 * so its marks clear (F3 r2 todo 68). One store commit, no writes when nothing changed, so
 * background tabs keep an honest badge after an approval round-trip.
 */
export function applyAgentOverviewToStore(store: BrowserStore, overview: BrowserAgentOverview | null): number {
  const origins = new Set<string>();
  for (const controller of overview?.controllers ?? []) {
    if (!isLiveBrowserAgentController(controller)) continue;
    for (const grant of controller.grants) {
      const origin = grant?.origin?.trim();
      if (origin) origins.add(origin);
    }
  }
  const leased = new Set((overview?.leases ?? []).map((lease) => lease.browserId));

  const prev = store.getState();
  const tabs: Record<string, BrowserStoreTab> = {};
  let changed = 0;
  for (const [browserId, tab] of Object.entries(prev.tabs)) {
    const origin = tab.private ? null : originOf(tab.url);
    const controlled = leased.has(browserId) || (origin !== null && origins.has(origin));
    if (controlled !== (tab.agentControlled ?? false)) {
      tabs[browserId] = { ...tab, agentControlled: controlled };
      changed += 1;
    }
  }
  if (changed === 0) return 0;
  store.setState((current) => ({ ...current, tabs: { ...current.tabs, ...tabs } }));
  store.reapRemotelyClosedTabs();
  return changed;
}

/**
 * A subscription that may be unavailable. `listen` throws synchronously when the host exposes
 * no event bridge (a web or remote build), and this hook is mounted by the shell in every mode:
 * a missing bridge has to mean "no live events", not an unhandled rejection on mount.
 */
function subscribeOrNothing(subscribe: () => Promise<UnlistenFn>): Promise<UnlistenFn> {
  try {
    return subscribe().catch(() => () => undefined);
  } catch {
    return Promise.resolve(() => undefined);
  }
}

/**
 * Keeps the global store live while the app runs: hydrates the eager startup sessions once, then
 * subscribes to host state changes (background tabs included) and to agent approval changes so
 * `agentControlled` stays accurate. Everything is unsubscribed on unmount or when disabled.
 */
export function useGlobalBrowserStoreSync(store: BrowserStore = browserStore, enabled = true) {
  useEffect(() => {
    if (!enabled) return;
    let disposed = false;
    let unlistenState: (() => void) | undefined;
    let unlistenAgent: (() => void) | undefined;
    let unlistenResumed: (() => void) | undefined;
    const stopRegistryBridge = typeof window !== "undefined" && "__TAURI_INTERNALS__" in window
      ? startBrowserRegistryBridge(store, {
          onError: (error) => {
            if (!disposed) console.warn("Browser registry sync failed:", extractRegistryErrorCode(error));
          },
          onCloseLocalSession: (liveBrowserId) => {
            void closeBrowser(liveBrowserId).catch(() => undefined);
          },
        })
      : undefined;

    let unsubscribeMedia: (() => void) | undefined;
    void import("../lib/browserMedia")
      .then(({ browserMediaStore }) => {
        if (disposed) return;
        const syncMediaFlags = () => {
          const mediaStates = browserMediaStore.getState();
          const currentTabs = store.getState().tabs;
          for (const tab of Object.values(currentTabs)) {
            const media = mediaStates.get(tab.browserId) ?? (tab.liveBrowserId ? mediaStates.get(tab.liveBrowserId) : undefined);
            const playingMedia = Boolean(media?.hasMedia && media.playing);
            if (playingMedia !== Boolean(tab.playingMedia)) {
              store.setTabRuntimeFlags(tab.browserId, { playingMedia });
            }
          }
        };
        unsubscribeMedia = browserMediaStore.subscribe(syncMediaFlags);
        syncMediaFlags();
      })
      .catch(() => undefined);

    const reportSuspended = () => {
      void reportSuspendedBrowsers(store).catch((error: unknown) => {
        if (!disposed) console.warn("Reporting suspended browser tabs failed:", error);
      });
    };
    const unsubscribeStore = store.subscribe(reportSuspended);
    deferredRestoreListeners.add(reportSuspended);
    reportSuspended();

    void hydrateGlobalBrowserStore(store).catch((error: unknown) => {
      if (!disposed) console.warn("Global browser hydration failed:", error);
    });

    const refreshAgentFlags = () => {
      void getBrowserAgentOverview()
        .then((overview) => {
          if (!disposed) applyAgentOverviewToStore(store, overview);
        })
        .catch(() => {
          // The authority is optional at startup (older builds, remote workspaces); flags stay put.
        });
    };

    void subscribeOrNothing(() => onBrowserStateChanged((payload) => {
      applyBrowserStateChangedToStore(store, payload);
    })).then((cleanup) => {
      if (disposed) cleanup();
      else unlistenState = cleanup;
    }).catch((error: unknown) => {
      if (!disposed) console.warn("Browser live state subscription failed:", error);
    });

    void subscribeOrNothing(() => onBrowserAgentApprovals(() => refreshAgentFlags())).then((cleanup) => {
      if (disposed) cleanup();
      else unlistenAgent = cleanup;
    }).catch(() => {
      // No approval bridge in this build: the badge simply never turns on.
    });

    // A controller leased a suspended tab and the host created its session: adopt it exactly as
    // showing the tab would, so its history, scroll and live state come back.
    void subscribeOrNothing(() => onBrowserSessionResumed(({ browserId }) => {
      void ensureBrowserSessionOnShow(browserId, store).catch((error: unknown) => {
        if (!disposed) console.warn("Adopting a resumed browser session failed:", error);
      });
    })).then((cleanup) => {
      if (disposed) cleanup();
      else unlistenResumed = cleanup;
    });

    refreshAgentFlags();

    return () => {
      disposed = true;
      stopRegistryBridge?.();
      unsubscribeMedia?.();
      unsubscribeStore();
      deferredRestoreListeners.delete(reportSuspended);
      unlistenState?.();
      unlistenAgent?.();
      unlistenResumed?.();
    };
  }, [store, enabled]);
}

/** Test seam: forget startup hydration so a test can hydrate a fresh store. */
export function resetGlobalBrowserHydration(): void {
  reportedSuspended = null;
  lastSuspendedStore = null;
  lastSuspendedTabsSnapshot = null;
  lastSuspendedDeferredRevision = -1;
  deferredLayoutRevision = 0;
  hydratedGlobalBrowserIds.clear();
  ensuredSessionIds.clear();
  deferredLayoutRestores.clear();
  deferredRestoreTasks.clear();
}
