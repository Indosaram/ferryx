import { emit, listen } from "@tauri-apps/api/event";

import { documentPageVisibility } from "./pageVisibility";
import type { UnifiedInboxItem } from "./attentionProjection";
import { PRIMARY_WINDOW_LABEL, currentWindowLabel, isAppWindowLabel, isDesktopRuntime } from "./windowIdentity";

/** Broadcast by every Ferryx window when its native focus changes: `{ label, focused }`. */
export const WINDOW_FOCUS_EVENT = "ferryx://window-focus";

export type WindowFocusPayload = { label: string; focused: boolean };

/** Broadcast by every Ferryx window when its unread badge contribution changes. */
export const WINDOW_BADGE_EVENT = "ferryx://window-badge";

export type WindowBadgePayload = { label: string; count: number };

/** Broadcast by a window that just started so the others republish their focus, claims and badge. */
export const WINDOW_STATE_REQUEST_EVENT = "ferryx://window-state-request";

/** Broadcast by every Ferryx window when the set of backend sessions in its store changes. */
export const WINDOW_SESSIONS_EVENT = "ferryx://window-sessions";

export type WindowSessionsPayload = { label: string; backendSessionIds: string[] };

/**
 * Notification ownership rule (multi-window).
 *
 * A terminal session lives in exactly one window's workspace store, and session-scoped backend
 * events (bell, agent state) are emitted only to the window that owns the session. Notifying is
 * therefore decided by ownership, not by focus:
 *
 *   notify  <=>  ownsSession  OR  (isPrimary AND no other window claims the session)
 *
 * - ownsSession: some session in THIS window's store has `backendSessionId === payload.sessionId`
 *   (payload ids are backend ids). The owner notifies even when another Ferryx window is focused,
 *   because the focused window never receives the event; the owner keeps today's per-window focus
 *   suppression (NotificationCoordinator.isFocused) for what it is showing itself.
 * - A backend that cannot resolve a live owner falls back to broadcasting, so every window sees
 *   the event. A non-owner secondary window never notifies; the primary window notifies only for a
 *   session no other window has announced (WINDOW_SESSIONS_EVENT), so a broadcast yields exactly
 *   one notification. A session announced late can race this; that window then stays silent.
 *
 * App-global state (such as the remote session selection) is not a per-event effect, so it uses the
 * focus-based rule below: the focused window publishes it, else the primary window. The Dock badge
 * is not part of this: the backend elects its own badge leader.
 */
export function shouldNotifyForSession(input: {
  ownsSession: boolean;
  isPrimary: boolean;
  claimedByOtherWindow: boolean;
}): boolean {
  return input.ownsSession || (input.isPrimary && !input.claimedByOtherWindow);
}

/** Backend session ids each other Ferryx window last announced holding in its store. */
export class SessionClaimTracker {
  private readonly claims = new Map<string, Set<string>>();

  constructor(readonly selfLabel: string) {}

  apply(payload: unknown): void {
    if (!payload || typeof payload !== "object") return;
    const { label, backendSessionIds } = payload as Partial<WindowSessionsPayload>;
    if (typeof label !== "string" || !isAppWindowLabel(label) || label === this.selfLabel) return;
    if (!Array.isArray(backendSessionIds)) return;
    const ids = backendSessionIds.filter((id): id is string => typeof id === "string" && id.length > 0);
    if (ids.length === 0) this.claims.delete(label);
    else this.claims.set(label, new Set(ids));
  }

  /** A closed window's sessions are adopted elsewhere; its stale claims must not mute main. */
  forget(label: string): void {
    this.claims.delete(label);
  }

  isClaimedByOtherWindow(backendSessionId: string): boolean {
    for (const ids of this.claims.values()) if (ids.has(backendSessionId)) return true;
    return false;
  }
}

export function isAppStateLeader(input: {
  selfFocused: boolean;
  anyAppWindowFocused: boolean;
  isPrimary: boolean;
}): boolean {
  return input.selfFocused || (!input.anyAppWindowFocused && input.isPrimary);
}

/** Labels of Ferryx windows that last reported themselves focused. */
export class WindowFocusTracker {
  private readonly focusedLabels = new Set<string>();
  private readonly listeners = new Set<() => void>();

  constructor(readonly selfLabel: string) {}

  apply(payload: unknown): void {
    if (!payload || typeof payload !== "object") return;
    const { label, focused } = payload as Partial<WindowFocusPayload>;
    if (typeof label !== "string" || !isAppWindowLabel(label) || typeof focused !== "boolean") return;
    const changed = focused ? !this.focusedLabels.has(label) : this.focusedLabels.has(label);
    if (!changed) return;
    if (focused) this.focusedLabels.add(label);
    else this.focusedLabels.delete(label);
    for (const listener of this.listeners) listener();
  }

  /** A closed window never reports blur; forget it so it cannot hold leadership. */
  forget(label: string): void {
    this.apply({ label, focused: false });
  }

  isSelfFocused(): boolean {
    return this.focusedLabels.has(this.selfLabel);
  }

  isAnyFocused(): boolean {
    return this.focusedLabels.size > 0;
  }

  subscribe(listener: () => void): () => void {
    this.listeners.add(listener);
    return () => {
      this.listeners.delete(listener);
    };
  }
}

let tracker: WindowFocusTracker | null = null;
let claimTracker: SessionClaimTracker | null = null;
let started = false;
const otherBadgeCounts = new Map<string, number>();
const windowStateListeners = new Set<() => void>();
let lastFocus: boolean | null = null;
let lastClaims: string[] | null = null;
let lastBadgeCount: number | null = null;

function notifyWindowState(): void {
  for (const listener of windowStateListeners) listener();
}

function applyBadge(payload: unknown, selfLabel: string): void {
  if (!payload || typeof payload !== "object") return;
  const { label, count } = payload as Partial<WindowBadgePayload>;
  if (typeof label !== "string" || !isAppWindowLabel(label) || label === selfLabel) return;
  if (typeof count !== "number" || !Number.isFinite(count) || count < 0) return;
  if (otherBadgeCounts.get(label) === count) return;
  if (count === 0) otherBadgeCounts.delete(label);
  else otherBadgeCounts.set(label, count);
  notifyWindowState();
}

function emitQuietly(event: string, payload: unknown): void {
  void Promise.resolve()
    .then(() => emit(event, payload))
    .catch(() => undefined);
}

function sharedTracker(): WindowFocusTracker {
  if (!tracker) tracker = new WindowFocusTracker(currentWindowLabel());
  return tracker;
}

function sharedClaims(): SessionClaimTracker {
  if (!claimTracker) claimTracker = new SessionClaimTracker(currentWindowLabel());
  return claimTracker;
}

/**
 * Starts listening to every Ferryx window's focus broadcast. This window's own focus is published
 * by `nativeWindowFocus.ts` (the single `onFocusChanged` subscription) through
 * `publishWindowFocus`. Idempotent; a no-op outside the desktop shell.
 */
export function startWindowFocusBroadcast(): void {
  if (started || !isDesktopRuntime()) return;
  started = true;
  const self = sharedTracker();
  const claims = sharedClaims();
  self.subscribe(notifyWindowState);
  const republish = () => {
    if (lastFocus !== null) emitQuietly(WINDOW_FOCUS_EVENT, { label: self.selfLabel, focused: lastFocus });
    if (lastClaims !== null) emitQuietly(WINDOW_SESSIONS_EVENT, { label: self.selfLabel, backendSessionIds: lastClaims });
    if (lastBadgeCount !== null) emitQuietly(WINDOW_BADGE_EVENT, { label: self.selfLabel, count: lastBadgeCount });
  };
  void Promise.all([
    listen<unknown>(WINDOW_FOCUS_EVENT, (event) => self.apply(event.payload)),
    listen<unknown>(WINDOW_SESSIONS_EVENT, (event) => claims.apply(event.payload)),
    listen<unknown>(WINDOW_BADGE_EVENT, (event) => applyBadge(event.payload, self.selfLabel)),
    listen<unknown>(WINDOW_STATE_REQUEST_EVENT, (event) => {
      const from = (event.payload as { label?: unknown } | null)?.label;
      if (from !== self.selfLabel) republish();
    }),
  ])
    .then(() => emitQuietly(WINDOW_STATE_REQUEST_EVENT, { label: self.selfLabel }))
    .catch((error: unknown) => console.warn("Window state broadcast unavailable", error));
  if (typeof window !== "undefined") {
    // Leaving leadership, claims and badge on unload keeps a closing window from muting the others.
    window.addEventListener("beforeunload", () => {
      publishWindowFocus(false);
      publishWindowSessions([]);
      publishWindowBadgeCount(0);
    });
  }
}

/** Broadcasts this window's unread badge contribution; the badge leader shows the app total. */
export function publishWindowBadgeCount(count: number): void {
  if (!started || lastBadgeCount === count) return;
  lastBadgeCount = count;
  emitQuietly(WINDOW_BADGE_EVENT, { label: sharedTracker().selfLabel, count });
}

/** The app-wide unread total: this window's count plus every other window's last broadcast. */
export function appBadgeTotal(selfCount: number): number {
  let total = selfCount;
  for (const count of otherBadgeCounts.values()) total += count;
  return total;
}

/** Fires when another window's focus or badge contribution changes. */
export function subscribeWindowStateChanges(listener: () => void): () => void {
  windowStateListeners.add(listener);
  return () => {
    windowStateListeners.delete(listener);
  };
}

/** Broadcasts the backend session ids held in this window's workspace store (mounted + parked). */
export function publishWindowSessions(backendSessionIds: readonly string[]): void {
  if (!started) return;
  lastClaims = [...backendSessionIds];
  emitQuietly(WINDOW_SESSIONS_EVENT, { label: sharedClaims().selfLabel, backendSessionIds: lastClaims });
}

/** Forgets a closed window's focus, session claims and attention items. */
export function forgetWindow(label: string): void {
  sharedTracker().forget(label);
  sharedClaims().forget(label);
  if (otherBadgeCounts.delete(label)) notifyWindowState();
  removeWindowAttentionItems(label);
}

/**
 * Whether this window fires the OS notification/sound for a backend session event it received.
 * `ownsSession` must be computed against this window's store by backendSessionId. Outside the
 * multi-window desktop shell (or before tracking starts) this is the single-window behavior:
 * every event the store resolved notifies.
 */
export function shouldThisWindowNotifyFor(backendSessionId: string | null | undefined, ownsSession: boolean): boolean {
  if (!started) return true;
  return shouldNotifyForSession({
    ownsSession,
    isPrimary: sharedClaims().selfLabel === PRIMARY_WINDOW_LABEL,
    claimedByOtherWindow: Boolean(backendSessionId) && sharedClaims().isClaimedByOtherWindow(backendSessionId as string),
  });
}

/** Records and broadcasts this window's native focus to every Ferryx window. */
export function publishWindowFocus(focused: boolean): void {
  if (!started) return;
  const self = sharedTracker();
  const payload: WindowFocusPayload = { label: self.selfLabel, focused };
  lastFocus = focused;
  self.apply(payload);
  // `emit` reaches every window, including this one; apply() ignores the duplicate.
  emitQuietly(WINDOW_FOCUS_EVENT, payload);
}

/** Whether this window publishes app-global state for all Ferryx windows. */
export function shouldThisWindowLeadAppState(isPrimary: boolean, fallbackSelfFocused: boolean): boolean {
  if (!started) return true;
  const self = sharedTracker();
  const selfFocused = self.isSelfFocused() || fallbackSelfFocused;
  return isAppStateLeader({ selfFocused, anyAppWindowFocused: selfFocused || self.isAnyFocused(), isPrimary });
}

export const WINDOW_ATTENTION_CHANNEL = "ferryx://window-attention";
export const WINDOW_ATTENTION_STORAGE_PREFIX = "ferryx.windowAttention:";
export const WINDOW_ATTENTION_STALE_MS = 15_000;
export const WINDOW_ATTENTION_HEARTBEAT_MS = 5_000;

export type WindowAttentionRecord = {
  windowId: string;
  updatedAtMs: number;
  items: UnifiedInboxItem[];
  /** Set while the publishing window is hidden, where Chromium throttles its heartbeat to 1/min. */
  hidden?: boolean;
};

/** Staleness allowance for a hidden publisher: intensive wake-up throttling (WebView2) delays timers to once a minute. */
export const WINDOW_ATTENTION_HIDDEN_STALE_MS = 180_000;

export function isAttentionRecordStale(record: WindowAttentionRecord, nowMs: number): boolean {
  return nowMs - record.updatedAtMs > (record.hidden ? WINDOW_ATTENTION_HIDDEN_STALE_MS : WINDOW_ATTENTION_STALE_MS);
}

type AttentionChannelMessage =
  | { type: "upsert"; record: WindowAttentionRecord }
  | { type: "remove"; windowId: string };

const peerAttentionRecords = new Map<string, WindowAttentionRecord>();
const peerAttentionListeners = new Set<() => void>();
const publishedSelfWindowIds = new Set<string>();
let peerAttentionVersion = 0;
let lastSelfAttentionRecord: WindowAttentionRecord | null = null;
let lastSelfAttentionFingerprint: string | null = null;
let attentionChannel: BroadcastChannel | null = null;
let attentionStorageHandler: ((event: StorageEvent) => void) | null = null;
let attentionUnloadHandler: (() => void) | null = null;
let attentionSweepTimer: ReturnType<typeof setInterval> | null = null;

function notifyPeerAttention(): void {
  peerAttentionVersion += 1;
  for (const listener of [...peerAttentionListeners]) listener();
}

function attentionStorageKey(windowId: string): string {
  return `${WINDOW_ATTENTION_STORAGE_PREFIX}${windowId}`;
}

function safeStorage(): Storage | null {
  try {
    return typeof localStorage !== "undefined" ? localStorage : null;
  } catch {
    return null;
  }
}

function isValidAttentionRecord(value: unknown): value is WindowAttentionRecord {
  if (!value || typeof value !== "object") return false;
  const candidate = value as Partial<WindowAttentionRecord>;
  return typeof candidate.windowId === "string"
    && isAppWindowLabel(candidate.windowId)
    && typeof candidate.updatedAtMs === "number"
    && Number.isFinite(candidate.updatedAtMs)
    && Array.isArray(candidate.items);
}

function canonicalAttentionKey(item: UnifiedInboxItem): string {
  return item.sessionRef ?? (item.workspaceId && item.sessionId ? `${item.workspaceId}:${item.sessionId}` : item.key);
}

function mergeAttentionItems(items: readonly UnifiedInboxItem[]): UnifiedInboxItem[] {
  const byKey = new Map<string, UnifiedInboxItem>();
  for (const item of items) {
    if (!item || typeof item.key !== "string" || !item.key) continue;
    const key = canonicalAttentionKey(item);
    const previous = byKey.get(key);
    if (!previous) {
      byKey.set(key, { ...item, key });
      continue;
    }
    const newer = item.returnAtMs > previous.returnAtMs ? item : previous;
    byKey.set(key, {
      ...newer,
      key,
      workspaceId: previous.workspaceId ?? item.workspaceId,
      sessionId: previous.sessionId ?? item.sessionId,
      tabId: previous.tabId ?? item.tabId,
      decision: item.decision ?? previous.decision,
      locationLabel: previous.sessionId ? previous.locationLabel : item.locationLabel,
    });
  }
  return [...byKey.values()];
}

function attentionItemsFingerprint(items: readonly UnifiedInboxItem[]): string {
  if (items.length === 0) return "[]";
  const sorted = [...items].sort((a, b) => (a.key < b.key ? -1 : a.key > b.key ? 1 : 0));
  return JSON.stringify(sorted);
}

function readStorageAttentionRecord(windowId: string): WindowAttentionRecord | null {
  const storage = safeStorage();
  if (!storage) return null;
  try {
    const raw = storage.getItem(attentionStorageKey(windowId));
    if (!raw) return null;
    const parsed = JSON.parse(raw) as unknown;
    return isValidAttentionRecord(parsed) ? parsed : null;
  } catch {
    return null;
  }
}

function writeAttentionRecordToStorage(record: WindowAttentionRecord): void {
  const storage = safeStorage();
  if (!storage) return;
  try {
    storage.setItem(attentionStorageKey(record.windowId), JSON.stringify(record));
  } catch {
    // Storage quota or privacy mode must never break in-memory attention sync.
  }
}

function deleteAttentionRecordFromStorage(windowId: string): void {
  const storage = safeStorage();
  if (!storage) return;
  try {
    storage.removeItem(attentionStorageKey(windowId));
  } catch {
    // Ignore storage removal errors during unload/cleanup.
  }
}

function readAllStorageAttentionRecords(): WindowAttentionRecord[] {
  const storage = safeStorage();
  if (!storage) return [];
  const records: WindowAttentionRecord[] = [];
  try {
    for (let index = 0; index < storage.length; index += 1) {
      const key = storage.key(index);
      if (!key || !key.startsWith(WINDOW_ATTENTION_STORAGE_PREFIX)) continue;
      const raw = storage.getItem(key);
      if (!raw) continue;
      try {
        const parsed = JSON.parse(raw) as unknown;
        if (isValidAttentionRecord(parsed)) records.push(parsed);
      } catch {
        // Ignore malformed entries from unrelated or crashed writes.
      }
    }
  } catch {
    return [];
  }
  return records;
}

function pruneStaleAttentionRecords(nowMs = Date.now()): boolean {
  const selfId = currentWindowLabel();
  let peerChanged = false;
  for (const [windowId, record] of [...peerAttentionRecords.entries()]) {
    if (isAttentionRecordStale(record, nowMs)) {
      peerAttentionRecords.delete(windowId);
      deleteAttentionRecordFromStorage(windowId);
      if (windowId !== selfId && record.items.length > 0) peerChanged = true;
    }
  }
  for (const record of readAllStorageAttentionRecords()) {
    if (isAttentionRecordStale(record, nowMs)) {
      const mem = peerAttentionRecords.get(record.windowId);
      peerAttentionRecords.delete(record.windowId);
      deleteAttentionRecordFromStorage(record.windowId);
      if (record.windowId !== selfId && (record.items.length > 0 || (mem?.items.length ?? 0) > 0)) {
        peerChanged = true;
      }
    }
  }
  return peerChanged;
}

function stopAttentionSweepTimerIfIdle(): void {
  if (!attentionSweepTimer) return;
  if (lastSelfAttentionRecord !== null || peerAttentionRecords.size > 0) return;
  if (readAllStorageAttentionRecords().length > 0) return;
  clearInterval(attentionSweepTimer);
  attentionSweepTimer = null;
}

function ensureAttentionSweepTimer(): void {
  if (attentionSweepTimer) return;
  attentionSweepTimer = setInterval(() => {
    const nowMs = Date.now();
    if (lastSelfAttentionRecord) {
      lastSelfAttentionRecord = { ...lastSelfAttentionRecord, updatedAtMs: nowMs, hidden: documentPageVisibility.isHidden() };
      writeAttentionRecordToStorage(lastSelfAttentionRecord);
      postAttentionChannelMessage({ type: "upsert", record: lastSelfAttentionRecord });
    }
    if (pruneStaleAttentionRecords(nowMs)) notifyPeerAttention();
    stopAttentionSweepTimerIfIdle();
  }, WINDOW_ATTENTION_HEARTBEAT_MS);
  if (
    typeof attentionSweepTimer === "object"
    && attentionSweepTimer !== null
    && "unref" in attentionSweepTimer
    && typeof (attentionSweepTimer as { unref?: unknown }).unref === "function"
  ) {
    (attentionSweepTimer as { unref: () => void }).unref();
  }
}

function postAttentionChannelMessage(message: AttentionChannelMessage): void {
  if (!attentionChannel) return;
  try {
    attentionChannel.postMessage(message);
  } catch {
    // Closed or unsupported channel in test/teardown environments.
  }
}

function ensureAttentionSyncStarted(): void {
  if (!attentionChannel && typeof BroadcastChannel !== "undefined") {
    try {
      attentionChannel = new BroadcastChannel(WINDOW_ATTENTION_CHANNEL);
      attentionChannel.onmessage = (event: MessageEvent<unknown>) => {
        const data = event.data as Partial<AttentionChannelMessage> | null;
        if (!data || typeof data !== "object") return;
        const selfId = currentWindowLabel();
        if (data.type === "upsert" && isValidAttentionRecord(data.record)) {
          if (data.record.windowId === selfId) return;
          const prev = peerAttentionRecords.get(data.record.windowId);
          if (prev && prev.updatedAtMs > data.record.updatedAtMs) return;
          const nextItems = mergeAttentionItems(data.record.items);
          const changed = prev
            ? attentionItemsFingerprint(prev.items) !== attentionItemsFingerprint(nextItems)
            : nextItems.length > 0;
          peerAttentionRecords.set(data.record.windowId, {
            ...data.record,
            items: nextItems,
          });
          ensureAttentionSweepTimer();
          if (changed) notifyPeerAttention();
          return;
        }
        if (data.type === "remove" && typeof data.windowId === "string" && isAppWindowLabel(data.windowId)) {
          if (data.windowId === selfId) return;
          const prev = peerAttentionRecords.get(data.windowId);
          const existed = peerAttentionRecords.delete(data.windowId);
          const storageHadItems = (readStorageAttentionRecord(data.windowId)?.items.length ?? 0) > 0;
          deleteAttentionRecordFromStorage(data.windowId);
          stopAttentionSweepTimerIfIdle();
          if ((existed && prev && prev.items.length > 0) || storageHadItems) notifyPeerAttention();
        }
      };
    } catch {
      attentionChannel = null;
    }
  }
  if (typeof window !== "undefined") {
    if (!attentionStorageHandler) {
      attentionStorageHandler = (event: StorageEvent) => {
        if (event.key !== null && !event.key.startsWith(WINDOW_ATTENTION_STORAGE_PREFIX)) return;
        const selfId = currentWindowLabel();
        if (event.key && event.newValue === null) {
          const windowId = event.key.slice(WINDOW_ATTENTION_STORAGE_PREFIX.length);
          if (windowId === selfId) return;
          const prev = peerAttentionRecords.get(windowId);
          const deleted = peerAttentionRecords.delete(windowId);
          stopAttentionSweepTimerIfIdle();
          if (deleted && prev && prev.items.length > 0) notifyPeerAttention();
          return;
        }
        if (event.key && event.newValue) {
          try {
            const parsed = JSON.parse(event.newValue) as unknown;
            if (!isValidAttentionRecord(parsed) || parsed.windowId === selfId) return;
            const prev = peerAttentionRecords.get(parsed.windowId);
            if (prev && prev.updatedAtMs > parsed.updatedAtMs) return;
            const nextItems = mergeAttentionItems(parsed.items);
            const changed = prev
              ? attentionItemsFingerprint(prev.items) !== attentionItemsFingerprint(nextItems)
              : nextItems.length > 0;
            peerAttentionRecords.set(parsed.windowId, { ...parsed, items: nextItems });
            ensureAttentionSweepTimer();
            if (changed) notifyPeerAttention();
          } catch {
            // Ignore malformed storage writes.
          }
          return;
        }
        if (event.key === null) {
          const hadPeerItems = [...peerAttentionRecords.values()].some((record) => record.items.length > 0);
          peerAttentionRecords.clear();
          stopAttentionSweepTimerIfIdle();
          if (hadPeerItems) notifyPeerAttention();
        }
      };
      window.addEventListener("storage", attentionStorageHandler);
    }
    if (!attentionUnloadHandler) {
      attentionUnloadHandler = () => {
        const selfIds = publishedSelfWindowIds.size > 0 ? [...publishedSelfWindowIds] : [currentWindowLabel()];
        for (const windowId of selfIds) removeWindowAttentionItems(windowId);
      };
      window.addEventListener("beforeunload", attentionUnloadHandler);
      window.addEventListener("pagehide", attentionUnloadHandler);
    }
  }
}

/**
 * Publishes this window's local unacknowledged UnifiedInboxItem[] over BroadcastChannel and a
 * localStorage heartbeat so peer windows can union attention without summing integer counts.
 */
export function publishWindowAttentionItems(
  items: readonly UnifiedInboxItem[],
  options?: { windowId?: string; nowMs?: number },
): void {
  const selfId = currentWindowLabel();
  const windowId = options?.windowId ?? selfId;
  if (!isAppWindowLabel(windowId)) return;
  const mergedItems = mergeAttentionItems(items);
  const nextFingerprint = attentionItemsFingerprint(mergedItems);

  if (windowId === selfId) {
    const prevFingerprint = lastSelfAttentionRecord?.windowId === windowId
      ? lastSelfAttentionFingerprint
      : null;
    if (
      prevFingerprint === nextFingerprint
      && lastSelfAttentionRecord !== null
      && (options?.nowMs === undefined || options.nowMs === lastSelfAttentionRecord.updatedAtMs)
    ) {
      return;
    }
    ensureAttentionSyncStarted();
    const nowMs = options?.nowMs ?? Date.now();
    const record: WindowAttentionRecord = {
      windowId,
      updatedAtMs: nowMs,
      items: mergedItems,
      hidden: documentPageVisibility.isHidden(),
    };
    publishedSelfWindowIds.add(windowId);
    lastSelfAttentionRecord = record;
    lastSelfAttentionFingerprint = nextFingerprint;
    ensureAttentionSweepTimer();
    writeAttentionRecordToStorage(record);
    if (prevFingerprint !== nextFingerprint) {
      postAttentionChannelMessage({ type: "upsert", record });
    }
    return;
  }

  ensureAttentionSyncStarted();
  const nowMs = options?.nowMs ?? Date.now();
  const prevRecord = peerAttentionRecords.get(windowId);
  const prevFingerprint = prevRecord ? attentionItemsFingerprint(prevRecord.items) : null;
  const record: WindowAttentionRecord = {
    windowId,
    updatedAtMs: nowMs,
    items: mergedItems,
  };
  peerAttentionRecords.set(windowId, record);
  ensureAttentionSweepTimer();
  if (prevFingerprint !== nextFingerprint || prevRecord?.updatedAtMs !== nowMs) {
    writeAttentionRecordToStorage(record);
    postAttentionChannelMessage({ type: "upsert", record });
  }
  const changed = prevRecord ? prevFingerprint !== nextFingerprint : mergedItems.length > 0;
  if (changed) notifyPeerAttention();
}

/** Removes a window's published attention record immediately (called on unload or close). */
export function removeWindowAttentionItems(windowId: string = currentWindowLabel()): void {
  if (!isAppWindowLabel(windowId)) return;
  const selfId = currentWindowLabel();
  const prev = peerAttentionRecords.get(windowId);
  const existed = peerAttentionRecords.delete(windowId);
  if (windowId === selfId || publishedSelfWindowIds.has(windowId)) {
    publishedSelfWindowIds.delete(windowId);
    if (lastSelfAttentionRecord?.windowId === windowId) {
      lastSelfAttentionRecord = null;
      lastSelfAttentionFingerprint = null;
    }
  }
  const storageRecord = readStorageAttentionRecord(windowId);
  const hadStorageKey = storageRecord !== null || Boolean(safeStorage()?.getItem(attentionStorageKey(windowId)));
  const hadPeerVisibleItems = (prev?.items.length ?? 0) > 0 || (storageRecord?.items.length ?? 0) > 0;
  deleteAttentionRecordFromStorage(windowId);
  if (existed || hadStorageKey) {
    postAttentionChannelMessage({ type: "remove", windowId });
  }
  stopAttentionSweepTimerIfIdle();
  if (windowId !== selfId && hadPeerVisibleItems) notifyPeerAttention();
}

/**
 * Reads live peer windows' attention records, evicting stale (> 15_000 ms) windows, and unions
 * items across live windows by canonical item.key (never summing integer counts).
 */
export function readPeerWindowAttentionItems(options?: {
  selfWindowId?: string | null;
  nowMs?: number;
}): UnifiedInboxItem[] {
  const selfWindowId = options?.selfWindowId === undefined ? currentWindowLabel() : options.selfWindowId;
  const nowMs = options?.nowMs ?? Date.now();
  const combined = new Map<string, WindowAttentionRecord>();

  for (const record of readAllStorageAttentionRecords()) {
    if (isAttentionRecordStale(record, nowMs)) {
      peerAttentionRecords.delete(record.windowId);
      deleteAttentionRecordFromStorage(record.windowId);
      continue;
    }
    const existing = combined.get(record.windowId);
    if (!existing || record.updatedAtMs >= existing.updatedAtMs) {
      combined.set(record.windowId, record);
    }
  }
  for (const [windowId, record] of [...peerAttentionRecords.entries()]) {
    if (isAttentionRecordStale(record, nowMs)) {
      peerAttentionRecords.delete(windowId);
      deleteAttentionRecordFromStorage(windowId);
      continue;
    }
    const existing = combined.get(windowId);
    if (!existing || record.updatedAtMs >= existing.updatedAtMs) {
      combined.set(windowId, record);
    }
  }

  const collected: UnifiedInboxItem[] = [];
  for (const record of combined.values()) {
    if (selfWindowId !== null && record.windowId === selfWindowId) continue;
    collected.push(...record.items);
  }
  return mergeAttentionItems(collected);
}

/** Subscribes to peer window attention changes, BroadcastChannel/storage updates, and expirations. */
export function subscribePeerWindowAttentionItems(listener: () => void): () => void {
  ensureAttentionSyncStarted();
  if (lastSelfAttentionRecord !== null || peerAttentionRecords.size > 0 || readAllStorageAttentionRecords().length > 0) {
    ensureAttentionSweepTimer();
  }
  peerAttentionListeners.add(listener);
  return () => {
    peerAttentionListeners.delete(listener);
  };
}

export function getPeerWindowAttentionVersion(): number {
  return peerAttentionVersion;
}

export function resetNotificationLeaderForTests(): void {
  tracker = null;
  claimTracker = null;
  started = false;
  otherBadgeCounts.clear();
  windowStateListeners.clear();
  lastFocus = null;
  lastClaims = null;
  lastBadgeCount = null;
  peerAttentionRecords.clear();
  peerAttentionListeners.clear();
  publishedSelfWindowIds.clear();
  peerAttentionVersion = 0;
  lastSelfAttentionRecord = null;
  lastSelfAttentionFingerprint = null;
  if (attentionSweepTimer) {
    clearInterval(attentionSweepTimer);
    attentionSweepTimer = null;
  }
  if (attentionChannel) {
    try {
      attentionChannel.close();
    } catch {
      // Ignore close errors.
    }
    attentionChannel = null;
  }
  if (typeof window !== "undefined") {
    if (attentionStorageHandler) {
      window.removeEventListener("storage", attentionStorageHandler);
      attentionStorageHandler = null;
    }
    if (attentionUnloadHandler) {
      window.removeEventListener("beforeunload", attentionUnloadHandler);
      window.removeEventListener("pagehide", attentionUnloadHandler);
      attentionUnloadHandler = null;
    }
  }
  const storage = safeStorage();
  if (storage) {
    try {
      const keysToRemove: string[] = [];
      for (let index = 0; index < storage.length; index += 1) {
        const key = storage.key(index);
        if (key && key.startsWith(WINDOW_ATTENTION_STORAGE_PREFIX)) keysToRemove.push(key);
      }
      for (const key of keysToRemove) storage.removeItem(key);
    } catch {
      // Ignore storage cleanup errors.
    }
  }
}
