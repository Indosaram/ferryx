import type { BrowserRegistryOp, BrowserRegistryPageState } from "./browserRegistryModel";
import { BROWSER_HISTORY_STORAGE_KEY, BROWSER_SCROLL_STORAGE_KEY } from "./storageKeys";
import type { BrowserStoreTab, BrowserTabPageState } from "../state/browserStore";

/** Minimum interval between shared `pageState` writes for any single tab (5 s). */
export const PAGE_STATE_WRITE_INTERVAL_MS = 5_000;

const DEFAULT_PROFILE_ID = "default";
const MIN_PAGE_STATE_ZOOM = 0.25;
const MAX_PAGE_STATE_ZOOM = 5.0;

/** A synced tab currently live on another paired online machine. */
export type RemoteLiveTabInfo = {
  tabId: string;
  hostId: string;
  machineId: string;
  machineName: string;
  remoteBrowserId: string;
  owner: "desktop" | "headless";
  state: "live";
  url?: string;
  title?: string;
};

/** Metadata offered by the tab chip and context menu to view a tab live on another machine. */
export type LiveViewOffer = {
  hostId: string;
  machineId: string;
  machineName: string;
  remoteBrowserId: string;
  owner: "desktop" | "headless";
  label: string;
};

/** Decision made when a user selects a synced tab on this machine. */
export type SyncedTabOpenStrategy =
  | {
      mode: "live-view";
      hostId: string;
      machineId: string;
      machineName: string;
      remoteBrowserId: string;
      reason: "foreign-localhost";
      label: string;
    }
  | {
      mode: "offline-only-on-machine";
      machineId: string;
      machineName: string;
      label: string;
    }
  | {
      mode: "open-local";
      profileId: string;
      restorePageState: BrowserTabPageState | null;
      liveViewOffer: LiveViewOffer | null;
    };

export type ResolveSyncedTabOpenStrategyInput = {
  tab: Pick<BrowserStoreTab, "browserId" | "tabId" | "url" | "profileId" | "originMachineId" | "pageState">;
  localMachineId?: string | null;
  remoteLiveTab?: RemoteLiveTabInfo | null;
  originMachineOnline?: boolean;
  originMachineName?: string | null;
  originHostId?: string | null;
  originRemoteBrowserId?: string | null;
};

/** Live conditions that keep a remotely closed tab open until the user leaves or keeps it. */
export type TabProtectionSignals = {
  isVisible: boolean;
  isPlayingMedia: boolean;
  hasUnsavedInput: boolean;
  isAgentDriven: boolean;
};

/** Non-blocking banner state shown on a live tab when another machine navigates it. */
export type PendingRemoteNavigation = {
  url: string;
  title?: string;
  machineId?: string;
  machineName: string;
  label: string;
  receivedAt: number;
};

export type RemoteLiveTabsLookup =
  | ReadonlyMap<string, RemoteLiveTabInfo>
  | ReadonlyMap<string, readonly RemoteLiveTabInfo[]>
  | readonly RemoteLiveTabInfo[];

export type LocalWorkspaceKeysLookup =
  | ReadonlySet<string>
  | readonly string[]
  | Readonly<Record<string, string>>;

/**
 * Returns `true` iff `url` is an http(s) URL targeting a machine-local loopback host:
 * `localhost`, `*.localhost`, `127.0.0.1`, or `::1` (`[::1]`).
 *
 * Uses WHATWG `URL` hostname parsing so substrings like `notlocalhost.example.com` or
 * `localhost.example.com` are never misclassified.
 */
export function isLocalhostUrl(url: string): boolean {
  const trimmed = url.trim();
  if (!trimmed) return false;
  let parsed: URL;
  try {
    parsed = new URL(trimmed);
  } catch {
    return false;
  }
  if (parsed.protocol !== "http:" && parsed.protocol !== "https:") return false;
  const host = parsed.hostname.toLowerCase().replace(/\.$/, "");
  if (!host) return false;
  if (host === "localhost" || host === "127.0.0.1" || host === "::1" || host === "[::1]") {
    return true;
  }
  return host.endsWith(".localhost") && host.length > ".localhost".length;
}

/**
 * Returns `true` when a tab holds a loopback URL owned by a DIFFERENT machine than this one.
 * Foreign localhost tabs never open a local webview on this machine.
 */
export function isForeignLocalhostTab(
  tab: Pick<BrowserStoreTab, "url" | "originMachineId"> | null | undefined,
  localMachineId: string | null | undefined,
): boolean {
  if (!tab) return false;
  const origin = tab.originMachineId?.trim();
  const local = localMachineId?.trim();
  if (!origin || !local || origin === local) return false;
  return isLocalhostUrl(tab.url);
}

/**
 * Normalizes a `pageState` payload to finite non-negative scroll coordinates and bounded zoom.
 * Returns `null` if `forUrl` is missing or any numeric field is non-finite or out of range.
 */
export function sanitizePageState(
  raw: BrowserTabPageState | BrowserRegistryPageState | null | undefined,
): BrowserTabPageState | null {
  if (!raw || typeof raw !== "object") return null;
  const forUrl = typeof raw.forUrl === "string" ? raw.forUrl.trim() : "";
  if (!forUrl) return null;
  if (
    typeof raw.scrollX !== "number"
    || !Number.isFinite(raw.scrollX)
    || raw.scrollX < 0
    || typeof raw.scrollY !== "number"
    || !Number.isFinite(raw.scrollY)
    || raw.scrollY < 0
    || typeof raw.zoom !== "number"
    || !Number.isFinite(raw.zoom)
    || raw.zoom < MIN_PAGE_STATE_ZOOM
    || raw.zoom > MAX_PAGE_STATE_ZOOM
  ) {
    return null;
  }
  return {
    scrollX: Math.max(0, Math.round(raw.scrollX)),
    scrollY: Math.max(0, Math.round(raw.scrollY)),
    zoom: Math.round(raw.zoom * 1000) / 1000,
    forUrl,
  };
}

/**
 * Scroll position and zoom from `pageState` are applied ONLY when `pageState.forUrl` matches
 * the exact loaded URL and all coordinates/zoom are finite and within valid bounds.
 */
export function shouldApplyPageState(
  pageState: BrowserTabPageState | BrowserRegistryPageState | null | undefined,
  currentUrl: string,
): pageState is BrowserTabPageState {
  const clean = sanitizePageState(pageState);
  if (!clean) return false;
  return clean.forUrl === currentUrl.trim();
}

function pageStatesEqual(a: BrowserTabPageState | null | undefined, b: BrowserTabPageState | null | undefined): boolean {
  if (!a || !b) return false;
  return a.scrollX === b.scrollX && a.scrollY === b.scrollY && a.zoom === b.zoom && a.forUrl === b.forUrl;
}

export type PageStateThrottleOptions = {
  intervalMs?: number;
  now?: () => number;
  onEmit: (op: Extract<BrowserRegistryOp, { op: "updateTabPageState" }>) => void;
  /** When `true`, schedules a single trailing `setTimeout` for buffered updates (for runtime UI). */
  autoSchedule?: boolean;
};

type PageStateSlot = {
  lastEmitAt: number | null;
  lastEmitted: BrowserTabPageState | null;
  pending: BrowserTabPageState | null;
  timer: ReturnType<typeof setTimeout> | null;
};

/**
 * Throttles `updateTabPageState` writes to at most once every 5 seconds per `tabId`,
 * deduplicating unchanged `{scrollX, scrollY, zoom, forUrl}` payloads.
 */
export class PageStateThrottle {
  private readonly intervalMs: number;
  private readonly now: () => number;
  private readonly onEmit: (op: Extract<BrowserRegistryOp, { op: "updateTabPageState" }>) => void;
  private readonly autoSchedule: boolean;
  private readonly slots = new Map<string, PageStateSlot>();

  constructor(options: PageStateThrottleOptions) {
    this.intervalMs = Math.max(1, options.intervalMs ?? PAGE_STATE_WRITE_INTERVAL_MS);
    this.now = options.now ?? (() => Date.now());
    this.onEmit = options.onEmit;
    this.autoSchedule = options.autoSchedule === true;
  }

  /**
   * Records a scroll/zoom snapshot for `tabId`. Emits immediately if no write occurred in the
   * last `intervalMs`, otherwise buffers the newest snapshot until the window elapses.
   * Returns `true` when emitted immediately, `false` when buffered or deduplicated.
   */
  record(tabId: string, state: BrowserTabPageState): boolean {
    const clean = sanitizePageState(state);
    if (!tabId.trim() || !clean) return false;
    let slot = this.slots.get(tabId);
    if (!slot) {
      slot = { lastEmitAt: null, lastEmitted: null, pending: null, timer: null };
      this.slots.set(tabId, slot);
    }

    if (pageStatesEqual(slot.lastEmitted, clean)) {
      slot.pending = null;
      this.clearSlotTimer(slot);
      return false;
    }

    const currentTime = this.now();
    if (slot.lastEmitAt === null || currentTime - slot.lastEmitAt >= this.intervalMs) {
      this.emitSlot(tabId, slot, clean, currentTime);
      return true;
    }

    slot.pending = clean;
    if (this.autoSchedule && slot.timer === null) {
      const targetSlot = slot;
      const lastEmitAt = slot.lastEmitAt;
      const remaining = Math.max(1, this.intervalMs - (currentTime - lastEmitAt));
      targetSlot.timer = setTimeout(() => {
        targetSlot.timer = null;
        this.flushDue(tabId);
      }, remaining);
    }
    return false;
  }

  /** Emits any buffered updates whose 5-second cooldown has elapsed. Returns emitted count. */
  flushDue(tabId?: string): number {
    const currentTime = this.now();
    let count = 0;
    const targets: Array<[string, PageStateSlot]> = tabId !== undefined
      ? (this.slots.has(tabId) ? [[tabId, this.slots.get(tabId)!]] : [])
      : [...this.slots.entries()];
    for (const [id, slot] of targets) {
      if (!slot.pending) continue;
      if (slot.lastEmitAt !== null && currentTime - slot.lastEmitAt < this.intervalMs) continue;
      const next = slot.pending;
      if (pageStatesEqual(slot.lastEmitted, next)) {
        slot.pending = null;
        this.clearSlotTimer(slot);
        continue;
      }
      this.emitSlot(id, slot, next, currentTime);
      count += 1;
    }
    return count;
  }

  /** Clears buffered state and any scheduled timer for `tabId`. */
  forget(tabId: string): void {
    const slot = this.slots.get(tabId);
    if (!slot) return;
    this.clearSlotTimer(slot);
    this.slots.delete(tabId);
  }

  /** Cancels all pending timers and releases state. */
  dispose(): void {
    for (const slot of this.slots.values()) {
      this.clearSlotTimer(slot);
    }
    this.slots.clear();
  }

  private emitSlot(tabId: string, slot: PageStateSlot, clean: BrowserTabPageState, at: number): void {
    this.clearSlotTimer(slot);
    slot.lastEmitAt = at;
    slot.lastEmitted = clean;
    slot.pending = null;
    this.onEmit({ op: "updateTabPageState", tabId, pageState: clean });
  }

  private clearSlotTimer(slot: PageStateSlot): void {
    if (slot.timer !== null) {
      clearTimeout(slot.timer);
      slot.timer = null;
    }
  }
}

function isRemoteLiveTabArray(
  value: RemoteLiveTabInfo | readonly RemoteLiveTabInfo[],
): value is readonly RemoteLiveTabInfo[] {
  return Array.isArray(value);
}

/**
 * Finds a remote live instance matching `tab` on another online machine, preferring the tab's
 * `originMachineId` when multiple machines have the tab open live.
 */
export function findRemoteLiveTabForTab(
  tab: Pick<BrowserStoreTab, "browserId" | "tabId" | "originMachineId">,
  remoteLiveTabs: RemoteLiveTabsLookup | null | undefined,
  localMachineId?: string | null,
): RemoteLiveTabInfo | null {
  if (!remoteLiveTabs) return null;
  const key = tab.tabId?.trim() || tab.browserId;
  if (!key) return null;
  const local = localMachineId?.trim() || undefined;
  const origin = tab.originMachineId?.trim() || undefined;

  let candidates: readonly RemoteLiveTabInfo[];
  if (Array.isArray(remoteLiveTabs)) {
    candidates = remoteLiveTabs.filter((entry) => entry.tabId === key);
  } else {
    const map = remoteLiveTabs as ReadonlyMap<string, RemoteLiveTabInfo | readonly RemoteLiveTabInfo[]>;
    const entry = map.get(key);
    if (!entry) return null;
    candidates = isRemoteLiveTabArray(entry) ? entry : [entry];
  }

  const eligible = candidates.filter(
    (entry) => entry.state === "live" && (!local || entry.machineId !== local),
  );
  if (eligible.length === 0) return null;
  if (origin) {
    const onOrigin = eligible.find((entry) => entry.machineId === origin);
    if (onOrigin) return onOrigin;
  }
  return eligible[0];
}

/** Builds the `"View live on <machine>"` chip/menu offer for a remote live tab. */
export function buildLiveViewOffer(remoteLiveTab: RemoteLiveTabInfo | null | undefined): LiveViewOffer | null {
  if (!remoteLiveTab || remoteLiveTab.state !== "live") return null;
  const machineName = remoteLiveTab.machineName.trim() || remoteLiveTab.machineId;
  return {
    hostId: remoteLiveTab.hostId,
    machineId: remoteLiveTab.machineId,
    machineName,
    remoteBrowserId: remoteLiveTab.remoteBrowserId,
    owner: remoteLiveTab.owner,
    label: `View live on ${machineName}`,
  };
}

/**
 * Resolves what happens when the user selects a synced tab on this machine:
 * - Foreign `localhost` (`localhost`, `*.localhost`, `127.0.0.1`, `[::1]`) belongs to
 *   `originMachineId`: opens via Live View when `originMachineId` is online, or shows
 *   `"Only on <machine>"` when offline (never opens a broken local session).
 * - Own `localhost` or any non-localhost URL: opens locally in the same `profileId` with this
 *   machine's login state, restoring `pageState` ONLY when `pageState.forUrl === tab.url`, and
 *   exposing a `"View live on <machine>"` offer whenever the tab is live on another online machine.
 */
export function resolveSyncedTabOpenStrategy(
  input: ResolveSyncedTabOpenStrategyInput,
): SyncedTabOpenStrategy {
  const { tab, localMachineId, remoteLiveTab, originMachineOnline, originMachineName, originHostId, originRemoteBrowserId } = input;
  const originMachineId = tab.originMachineId?.trim() || undefined;
  const local = localMachineId?.trim() || undefined;

  if (isForeignLocalhostTab(tab, local)) {
    const originLiveTab = remoteLiveTab && remoteLiveTab.machineId === originMachineId && remoteLiveTab.state === "live"
      ? remoteLiveTab
      : null;
    const machineName = originMachineName?.trim()
      || originLiveTab?.machineName.trim()
      || originMachineId!;
    const isOnline = originMachineOnline ?? Boolean(originLiveTab);
    if (isOnline) {
      const hostId = originLiveTab?.hostId || originHostId?.trim() || originMachineId!;
      const remoteBrowserId = originLiveTab?.remoteBrowserId
        || originRemoteBrowserId?.trim()
        || tab.tabId
        || tab.browserId;
      return {
        mode: "live-view",
        hostId,
        machineId: originMachineId!,
        machineName,
        remoteBrowserId,
        reason: "foreign-localhost",
        label: `View live on ${machineName}`,
      };
    }
    return {
      mode: "offline-only-on-machine",
      machineId: originMachineId!,
      machineName,
      label: `Only on ${machineName}`,
    };
  }

  const profileId = tab.profileId?.trim() || DEFAULT_PROFILE_ID;
  const restorePageState = shouldApplyPageState(tab.pageState, tab.url)
    ? sanitizePageState(tab.pageState)
    : null;
  const eligibleRemote = remoteLiveTab && remoteLiveTab.state === "live" && (!local || remoteLiveTab.machineId !== local)
    ? remoteLiveTab
    : null;
  return {
    mode: "open-local",
    profileId,
    restorePageState,
    liveViewOffer: buildLiveViewOffer(eligibleRemote),
  };
}

/**
 * A live tab is protected from immediate remote close iff it is visible, playing media, has
 * unsaved user form input, or is currently driven by an agent.
 */
export function isTabProtectedFromRemoteClose(
  signals: Partial<TabProtectionSignals> | null | undefined,
): boolean {
  if (!signals) return false;
  return Boolean(
    signals.isVisible
    || signals.isPlayingMedia
    || signals.hasUnsavedInput
    || signals.isAgentDriven,
  );
}

/**
 * Computes the non-blocking `"Newer address from <machine>"` banner payload for a LIVE tab when
 * another machine updates the shared URL. A live page is never auto-navigated under the user.
 */
export function resolveRemoteNavigationForLiveTab(input: {
  localLiveUrl: string;
  incomingSharedUrl: string;
  incomingTitle?: string;
  sourceMachineId?: string;
  sourceMachineName?: string;
  dismissedUrl?: string | null;
  now?: number;
}): PendingRemoteNavigation | null {
  const localUrl = input.localLiveUrl.trim();
  const incomingUrl = input.incomingSharedUrl.trim();
  if (!incomingUrl || incomingUrl === localUrl) return null;
  if (input.dismissedUrl && input.dismissedUrl.trim() === incomingUrl) return null;
  const machineName = input.sourceMachineName?.trim() || input.sourceMachineId?.trim() || "another device";
  return {
    url: incomingUrl,
    ...(input.incomingTitle?.trim() ? { title: input.incomingTitle.trim() } : {}),
    ...(input.sourceMachineId?.trim() ? { machineId: input.sourceMachineId.trim() } : {}),
    machineName,
    label: `Newer address from ${machineName}`,
    receivedAt: input.now ?? Date.now(),
  };
}

/**
 * Worktree-tagged tabs (`originWorkspaceKey`) keep/display their workspace tag ONLY on machines
 * where that workspace exists locally. Returns `null` wherever the workspace is absent.
 */
export function resolveVisibleWorkspaceTag(
  originWorkspaceKey: string | null | undefined,
  localWorkspaceKeys: LocalWorkspaceKeysLookup | null | undefined,
): string | null {
  const key = originWorkspaceKey?.trim();
  if (!key || !localWorkspaceKeys) return null;
  if (typeof (localWorkspaceKeys as ReadonlySet<string>).has === "function") {
    return (localWorkspaceKeys as ReadonlySet<string>).has(key) ? key : null;
  }
  if (Array.isArray(localWorkspaceKeys)) {
    return localWorkspaceKeys.includes(key) ? key : null;
  }
  const record = localWorkspaceKeys as Readonly<Record<string, string>>;
  if (Object.prototype.hasOwnProperty.call(record, key)) {
    const label = record[key]?.trim();
    return label || key;
  }
  return null;
}

export type ClearLocalProfileDataOptions = {
  storage?: Storage | null;
  /** Tab ids belonging to `profileId` whose local scroll/nav caches should be cleared. */
  profileTabIds?: readonly string[];
  clearTabNavigation?: (browserId: string) => void;
  clearHostProfileData?: (profileId: string) => Promise<void>;
};

/**
 * Clears local browsing data (cached history/scroll/per-tab navigation stacks and optional local
 * host storage) for a single profile on THIS machine only. Never emits `closeTab`, `deleteProfile`,
 * or any shared registry mutation — synced tabs and other machines' profiles stay intact.
 */
export async function clearLocalProfileData(
  profileId: string,
  options: ClearLocalProfileDataOptions = {},
): Promise<void> {
  const trimmedProfile = profileId.trim();
  if (!trimmedProfile) return;
  const storage = options.storage !== undefined
    ? options.storage
    : (typeof window !== "undefined" ? (() => { try { return window.localStorage; } catch { return null; } })() : null);

  const tabIdSet = new Set((options.profileTabIds ?? []).filter(Boolean));
  if (storage) {
    if (tabIdSet.size > 0) {
      try {
        const rawScroll = storage.getItem(BROWSER_SCROLL_STORAGE_KEY);
        if (rawScroll) {
          const parsed = JSON.parse(rawScroll) as Record<string, unknown>;
          if (parsed && typeof parsed === "object" && !Array.isArray(parsed)) {
            let changed = false;
            for (const key of Object.keys(parsed)) {
              for (const id of tabIdSet) {
                if (key.startsWith(`${id}:`)) {
                  delete parsed[key];
                  changed = true;
                  break;
                }
              }
            }
            if (changed) storage.setItem(BROWSER_SCROLL_STORAGE_KEY, JSON.stringify(parsed));
          }
        }
      } catch {
        // Ignore malformed or disabled storage.
      }
      try {
        const rawHistory = storage.getItem(BROWSER_HISTORY_STORAGE_KEY);
        if (rawHistory) {
          const parsed = JSON.parse(rawHistory);
          if (Array.isArray(parsed)) {
            const filtered = parsed.filter((entry) => {
              if (!entry || typeof entry !== "object") return true;
              const bid = (entry as { browserId?: unknown }).browserId;
              return typeof bid !== "string" || !tabIdSet.has(bid);
            });
            if (filtered.length !== parsed.length) {
              storage.setItem(BROWSER_HISTORY_STORAGE_KEY, JSON.stringify(filtered));
            }
          }
        }
      } catch {
        // Ignore malformed or disabled storage.
      }
    }
  }

  for (const id of tabIdSet) {
    options.clearTabNavigation?.(id);
  }
  if (options.clearHostProfileData) {
    await options.clearHostProfileData(trimmedProfile);
  }
}
