import { useSyncExternalStore } from "react";

import { useExternalSelector } from "../state/workspaceStateStore";
import type { ActivitySummary, TerminalActivity } from "./activity";
import {
  EMPTY_ATTENTION_SNAPSHOT,
  attentionKindToTerminalActivityState,
  isAttentionItemActive,
  type AttentionCounts,
  type AttentionItem,
  type AttentionKey,
  type AttentionSnapshot,
} from "./attentionTypes";
import { isDesktopShell } from "./clientRuntime";
import { owningBackendSessionId } from "./pairedSessionOwners";
import { getAttentionSnapshot as fetchAttentionSnapshot, isTauriRuntime, onAttentionSnapshotUpdated } from "./tauri";
import type { LayoutState, TerminalSession, Worktree } from "./types";

let currentSnapshot: AttentionSnapshot = EMPTY_ATTENTION_SNAPSHOT;
const listeners = new Set<() => void>();
let dismissedChattyKeys = new Set<string>();
let started = false;
let generation = 0;
let unlistenFn: (() => void) | null = null;
let testOverrideActive = false;

function notifyListeners(): void {
  for (const listener of [...listeners]) {
    listener();
  }
}

function applySnapshot(next: AttentionSnapshot, force = false): void {
  if (!next || typeof next !== "object") return;
  if (!force && next.revision < currentSnapshot.revision) return;
  if (next === currentSnapshot) return;
  if (next.chattyPrompt === null) dismissedChattyKeys.clear();
  currentSnapshot = next;
  notifyListeners();
}

function start(): void {
  if (started || testOverrideActive || !isDesktopShell(isTauriRuntime())) return;
  started = true;
  const epoch = ++generation;

  void onAttentionSnapshotUpdated((snapshot) => {
    if (epoch !== generation || testOverrideActive) return;
    applySnapshot(snapshot);
  }).then(
    (unlisten) => {
      if (epoch !== generation || !started) {
        unlisten();
        return;
      }
      unlistenFn = unlisten;
    },
    () => undefined,
  );

  void fetchAttentionSnapshot().then(
    (snapshot) => {
      if (epoch !== generation || testOverrideActive) return;
      applySnapshot(snapshot);
    },
    () => undefined,
  );
}

export function stopAttentionStore(): void {
  generation += 1;
  started = false;
  if (unlistenFn) {
    const unlisten = unlistenFn;
    unlistenFn = null;
    unlisten();
  }
}

export function subscribeAttentionSnapshot(listener: () => void): () => void {
  listeners.add(listener);
  if (!started) start();
  return () => {
    listeners.delete(listener);
    if (listeners.size === 0) {
      stopAttentionStore();
    }
  };
}

export function getAttentionSnapshot(): AttentionSnapshot {
  return currentSnapshot;
}

/** Hides the chatty banner for this snapshot episode without muting the session. */
export function dismissChattyPrompt(sessionRef: string): void {
  dismissedChattyKeys.add(sessionRef);
  notifyListeners();
}
export function isChattyPromptDismissed(sessionRef: string): boolean {
  return dismissedChattyKeys.has(sessionRef);
}

export function useAttentionStore(): AttentionSnapshot {
  return useSyncExternalStore(
    subscribeAttentionSnapshot,
    getAttentionSnapshot,
    getAttentionSnapshot,
  );
}

export function useAttentionSelector<T>(
  selector: (snapshot: AttentionSnapshot) => T,
  isEqual: (a: T, b: T) => boolean = Object.is,
): T {
  return useExternalSelector(
    subscribeAttentionSnapshot,
    getAttentionSnapshot,
    selector,
    isEqual,
  );
}

const selectCounts = (snapshot: AttentionSnapshot): AttentionCounts => snapshot.counts;

export function useAttentionCounts(): AttentionCounts {
  return useAttentionSelector(selectCounts);
}

export function setAttentionSnapshotForTests(snapshot: AttentionSnapshot): void {
  testOverrideActive = true;
  stopAttentionStore();
  dismissedChattyKeys.clear();
  currentSnapshot = snapshot;
  notifyListeners();
}

export function resetAttentionStoreForTests(): void {
  testOverrideActive = false;
  stopAttentionStore();
  currentSnapshot = EMPTY_ATTENTION_SNAPSHOT;
  listeners.clear();
}

function itemPriority(item: AttentionItem): number {
  switch (item.kind) {
    case "approval":
    case "question":
    case "failed":
      return 3;
    case "completed":
      return 2;
    case "bell":
      return 1;
    default:
      return 0;
  }
}

/**
 * Active session items by the id each session has on the machine that runs it. An alert read from a
 * paired pane's output can carry the pane's proxy id; it lands under the same key as the owner's items.
 */
export function selectAttentionByBackendSessionId(
  snapshot: AttentionSnapshot,
): Map<string, AttentionItem> {
  const byBackendId = new Map<string, AttentionItem>();
  for (const item of snapshot.items) {
    if (item.key.type !== "session" || !isAttentionItemActive(item)) continue;
    const bid = owningBackendSessionId("", item.key.backendSessionId);
    const existing = byBackendId.get(bid);
    if (!existing || itemPriority(item) > itemPriority(existing) || (itemPriority(item) === itemPriority(existing) && item.updatedAtMs > existing.updatedAtMs)) {
      byBackendId.set(bid, item);
    }
  }
  return byBackendId;
}

/** A paired pane holds a proxy id, while its item carries the session id its own machine uses. */
function itemOfPane(
  byBackendId: ReadonlyMap<string, AttentionItem>,
  session: TerminalSession | undefined,
): AttentionItem | undefined {
  if (!session?.backendSessionId) return undefined;
  return byBackendId.get(owningBackendSessionId(session.id, session.backendSessionId));
}

export function selectAttentionItemForSession(
  snapshot: AttentionSnapshot,
  backendSessionId: string | null | undefined,
  hostId?: string | null,
): AttentionItem | null {
  if (!backendSessionId) return null;
  let fallback: AttentionItem | null = null;
  for (const item of snapshot.items) {
    if (item.key.type !== "session" || item.key.backendSessionId !== backendSessionId || !isAttentionItemActive(item)) {
      continue;
    }
    if (hostId && item.key.hostId === hostId) return item;
    if (!fallback || itemPriority(item) > itemPriority(fallback)) {
      fallback = item;
    }
  }
  return fallback;
}

export function selectAttentionForKey(
  snapshot: AttentionSnapshot,
  key: AttentionKey,
): AttentionItem | null {
  for (const item of snapshot.items) {
    if (item.key.type !== key.type) continue;
    if (
      key.type === "session" &&
      item.key.type === "session" &&
      item.key.hostId === key.hostId &&
      item.key.backendSessionId === key.backendSessionId
    ) {
      return item;
    }
    if (
      key.type === "mail" &&
      item.key.type === "mail" &&
      item.key.accountId === key.accountId &&
      item.key.emailId === key.emailId
    ) {
      return item;
    }
    if (
      key.type === "browserApproval" &&
      item.key.type === "browserApproval" &&
      item.key.approvalId === key.approvalId
    ) {
      return item;
    }
  }
  return null;
}

/**
 * Overlays Rust's authoritative active attention onto per-pane `TerminalActivity`
 * keyed by `backendSessionId`, so pane borders, tab indicators, and worktree dots
 * reflect Rust's state without duplicating unread bookkeeping in React.
 */
export function overlayAttentionOnPaneActivity(
  snapshot: AttentionSnapshot,
  sessions: Readonly<Record<string, TerminalSession>>,
  localActivityBySessionId: Readonly<Record<string, TerminalActivity | undefined>>,
  precomputedByBackendId?: ReadonlyMap<string, AttentionItem>,
): Record<string, TerminalActivity> {
  const byBackendId = precomputedByBackendId ?? selectAttentionByBackendSessionId(snapshot);
  const result: Record<string, TerminalActivity> = {};
  for (const [sessionId, session] of Object.entries(sessions)) {
    const local = localActivityBySessionId[sessionId];
    const activeItem = itemOfPane(byBackendId, session);
    if (!activeItem) {
      if (local) {
        // Local working state stays visible; any stale local done/waiting without an active
        // Rust attention item is cleared when Rust owns the snapshot (revision > 0).
        result[sessionId] = snapshot.revision > 0 && local.state !== "working"
          ? { ...local, seen: true }
          : local;
      }
      continue;
    }
    const mappedState = attentionKindToTerminalActivityState(activeItem.kind);
    if (!mappedState) {
      if (local) result[sessionId] = local;
      continue;
    }
    // Live local working state takes precedence visually if the pane is actively spinning.
    if (local?.state === "working" && mappedState === "done") {
      result[sessionId] = local;
      continue;
    }
    result[sessionId] = {
      ...(local ?? {
        state: mappedState,
        title: activeItem.title,
        isAgent: activeItem.kind !== "bell",
        ...(activeItem.agentLabel ? { agentType: activeItem.agentLabel.toLowerCase() } : {}),
      }),
      state: mappedState,
      seen: false,
      failed: activeItem.kind === "failed",
      ...(activeItem.kind === "approval" ? { kind: "permission" as const } : activeItem.kind === "question" ? { kind: "question" as const } : {}),
      ...(activeItem.episodeId ? { episodeId: activeItem.episodeId } : {}),
    };
  }
  return result;
}

type OverlayAttentionCounts = {
  waitingCount: number;
  doneCount: number;
  failedCount: number;
  hasUnread: boolean;
};

function countAttentionItems(items: Iterable<AttentionItem>): OverlayAttentionCounts {
  const counts: OverlayAttentionCounts = { waitingCount: 0, doneCount: 0, failedCount: 0, hasUnread: false };
  for (const item of items) {
    if (item.kind === "failed") {
      counts.failedCount += 1;
      counts.waitingCount += 1;
    } else if (item.kind === "approval" || item.kind === "question") {
      counts.waitingCount += 1;
    } else if (item.kind === "completed") {
      counts.doneCount += 1;
      counts.hasUnread = true;
    } else if (item.kind === "bell") {
      counts.hasUnread = true;
    }
  }
  return counts;
}

function applyOverlayAttentionCounts(
  base: ActivitySummary | undefined,
  counts: OverlayAttentionCounts,
  rustOwnsTruth: boolean,
): ActivitySummary | undefined {
  const { waitingCount, doneCount, failedCount, hasUnread } = counts;
  if (waitingCount === 0 && doneCount === 0 && failedCount === 0 && !hasUnread) {
    if (
      base &&
      rustOwnsTruth &&
      (base.hasWaiting ||
        base.hasDone ||
        base.hasUnread ||
        base.hasFailed ||
        base.waitingCount > 0 ||
        base.doneCount > 0 ||
        (base.failedCount ?? 0) > 0 ||
        base.outcome === "error")
    ) {
      const { outcome: baseOutcome, ...restBase } = base;
      return {
        ...restBase,
        waitingCount: 0,
        doneCount: 0,
        failedCount: 0,
        hasWaiting: false,
        hasDone: false,
        hasUnread: false,
        hasFailed: false,
        ...(baseOutcome && baseOutcome !== "error" ? { outcome: baseOutcome } : {}),
      };
    }
    return base;
  }

  const nextOutcome =
    failedCount > 0
      ? ("error" as const)
      : rustOwnsTruth && base?.outcome === "error"
        ? undefined
        : base?.outcome;

  return {
    workingCount: base?.workingCount ?? 0,
    runningCount: base?.runningCount ?? 0,
    hasWorking: base?.hasWorking ?? false,
    waitingCount: rustOwnsTruth ? waitingCount : Math.max(base?.waitingCount ?? 0, waitingCount),
    doneCount: rustOwnsTruth ? doneCount : Math.max(base?.doneCount ?? 0, doneCount),
    failedCount: rustOwnsTruth ? failedCount : Math.max(base?.failedCount ?? 0, failedCount),
    hasWaiting: rustOwnsTruth ? waitingCount > 0 : (base?.hasWaiting ?? false) || waitingCount > 0,
    hasDone: rustOwnsTruth ? doneCount > 0 : (base?.hasDone ?? false) || doneCount > 0,
    hasUnread: rustOwnsTruth ? hasUnread : (base?.hasUnread ?? false) || hasUnread,
    hasFailed: rustOwnsTruth ? failedCount > 0 : (base?.hasFailed ?? false) || failedCount > 0,
    ...(base?.agentType ? { agentType: base.agentType } : {}),
    ...(base?.hasStale ? { hasStale: base.hasStale } : {}),
    ...(nextOutcome ? { outcome: nextOutcome } : {}),
  };
}

/** The same overlay for a session no pane shows, so its worktree row agrees with the Inbox. */
export function overlayAttentionOnUnmountedSession(
  snapshot: AttentionSnapshot,
  byBackendId: ReadonlyMap<string, AttentionItem>,
  backendSessionId: string,
  local: ActivitySummary | undefined,
): ActivitySummary | undefined {
  const item = byBackendId.get(backendSessionId);
  return applyOverlayAttentionCounts(local, countAttentionItems(item ? [item] : []), snapshot.revision > 0);
}

export function overlayAttentionOnTabSummaries(
  snapshot: AttentionSnapshot,
  layout: LayoutState,
  sessions: Readonly<Record<string, TerminalSession>>,
  localTabActivity: Readonly<Record<string, ActivitySummary | undefined>>,
  worktreeLayouts?: Readonly<Record<string, LayoutState>>,
  precomputedByBackendId?: ReadonlyMap<string, AttentionItem>,
): Record<string, ActivitySummary | undefined> {
  if (snapshot.items.length === 0 && snapshot.revision === 0) return { ...localTabActivity };
  const byBackendId = precomputedByBackendId ?? selectAttentionByBackendSessionId(snapshot);
  if (byBackendId.size === 0 && snapshot.revision === 0) return { ...localTabActivity };
  const result: Record<string, ActivitySummary | undefined> = { ...localTabActivity };
  const rustOwnsTruth = snapshot.revision > 0;

  const allLayouts: LayoutState[] = [layout];
  if (worktreeLayouts) {
    for (const candidate of Object.values(worktreeLayouts)) {
      if (candidate && candidate !== layout) allLayouts.push(candidate);
    }
  }

  const processedTabIds = new Set<string>();
  for (const candidateLayout of allLayouts) {
    for (const tab of candidateLayout.tabs) {
      if (processedTabIds.has(tab.id)) continue;
      processedTabIds.add(tab.id);
      const paneLayout = candidateLayout.layoutsByTabId?.[tab.id];
      const sids = new Set<string>();
      if (paneLayout) {
        for (const sid of Object.values(paneLayout.sessionIdsByLeafId)) {
          if (sid) sids.add(sid);
        }
      }
      if (sids.size === 0 && "sessionId" in tab && tab.sessionId) {
        sids.add(tab.sessionId);
      }

      const items = [...sids].flatMap((sid) => itemOfPane(byBackendId, sessions[sid]) ?? []);
      const next = applyOverlayAttentionCounts(result[tab.id], countAttentionItems(items), rustOwnsTruth);
      if (next !== undefined) {
        result[tab.id] = next;
      }
    }
  }
  return result;
}

/**
 * Path normalization matching `workspaceStore.canonicalWorktreeKey`; kept local because
 * `workspaceStore.ts` imports this module.
 */
function canonicalWorktreeKey(path: string): string {
  if (!path) return "";
  if (/^\\\\\?\\/.test(path) || /^\\\\[^\\]/.test(path) || /^[a-zA-Z]:[\\/]/.test(path)) {
    const stripped = path.replace(/^\\\\\?\\UNC\\/i, "\\\\").replace(/^\\\\\?\\/, "");
    return stripped.replace(/\\/g, "/").replace(/\/+$/, "").toLowerCase();
  }
  return path.replace(/\/+$/, "");
}

export function overlayAttentionOnWorktreeSummaries(
  snapshot: AttentionSnapshot,
  worktrees: readonly Worktree[],
  sessions: Readonly<Record<string, TerminalSession>>,
  localWorktreeActivity: Readonly<Record<string, ActivitySummary | undefined>>,
  precomputedByBackendId?: ReadonlyMap<string, AttentionItem>,
): Record<string, ActivitySummary | undefined> {
  if (snapshot.items.length === 0 && snapshot.revision === 0) return { ...localWorktreeActivity };
  const byBackendId = precomputedByBackendId ?? selectAttentionByBackendSessionId(snapshot);
  const result: Record<string, ActivitySummary | undefined> = { ...localWorktreeActivity };
  const rustOwnsTruth = snapshot.revision > 0;

  const itemsByWorktreePath = new Map<string, AttentionItem[]>();
  for (const session of Object.values(sessions)) {
    const item = itemOfPane(byBackendId, session);
    if (!item) continue;
    const wtPath = session.worktreePath ?? session.cwd;
    if (!wtPath) continue;
    const key = canonicalWorktreeKey(wtPath);
    const list = itemsByWorktreePath.get(key) ?? [];
    list.push(item);
    itemsByWorktreePath.set(key, list);
  }

  for (const wt of worktrees) {
    const items = itemsByWorktreePath.get(canonicalWorktreeKey(wt.path)) ?? [];
    const next = applyOverlayAttentionCounts(result[wt.path], countAttentionItems(items), rustOwnsTruth);
    if (next !== undefined) {
      result[wt.path] = next;
    }
  }
  return result;
}

if (import.meta.hot) {
  import.meta.hot.dispose(() => {
    stopAttentionStore();
    listeners.clear();
  });
}
