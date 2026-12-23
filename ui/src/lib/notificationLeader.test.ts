import { afterEach, describe, expect, it, vi } from "vitest";

(globalThis as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__ = {};
vi.mock("@tauri-apps/api/event", () => ({ emit: vi.fn(() => Promise.resolve()), listen: vi.fn(() => Promise.resolve(() => undefined)) }));

import type { UnifiedInboxItem } from "./attentionProjection";
import {
  SessionClaimTracker,
  WINDOW_ATTENTION_HIDDEN_STALE_MS,
  WINDOW_ATTENTION_STALE_MS,
  isAttentionRecordStale,
  WINDOW_ATTENTION_STORAGE_PREFIX,
  WindowFocusTracker,
  getPeerWindowAttentionVersion,
  isAppStateLeader,
  publishWindowAttentionItems,
  publishWindowFocus,
  readPeerWindowAttentionItems,
  removeWindowAttentionItems,
  resetNotificationLeaderForTests,
  shouldNotifyForSession,
  shouldThisWindowNotifyFor,
  startWindowFocusBroadcast,
  subscribePeerWindowAttentionItems,
} from "./notificationLeader";

afterEach(resetNotificationLeaderForTests);

type FakeWindow = { label: string; focused: boolean; backendSessionIds: Set<string>; claims: SessionClaimTracker };

function fakeWindows(spec: Record<string, { focused?: boolean; sessions?: string[] }>): FakeWindow[] {
  const windows = Object.entries(spec).map(([label, value]) => ({
    label,
    focused: value.focused ?? false,
    backendSessionIds: new Set(value.sessions ?? []),
    claims: new SessionClaimTracker(label),
  }));
  for (const from of windows) {
    for (const to of windows) to.claims.apply({ label: from.label, backendSessionIds: [...from.backendSessionIds] });
  }
  return windows;
}

/** Labels of the windows that fire an OS notification for one backend event delivered to `receivers`. */
function notifiers(backendSessionId: string, receivers: FakeWindow[]): string[] {
  return receivers
    .filter((window) => shouldNotifyForSession({
      ownsSession: window.backendSessionIds.has(backendSessionId),
      isPrimary: window.label === "main",
      claimedByOtherWindow: window.claims.isClaimedByOtherWindow(backendSessionId),
    }))
    .map((window) => window.label);
}

describe("notification ownership rule", () => {
  it("(a) an unfocused owner notifies once while another window is focused", () => {
    const windows = fakeWindows({ main: { focused: true }, "ws-x": { sessions: ["b1"] } });
    // Session-scoped events reach only the owner window.
    expect(notifiers("b1", [windows[1]])).toEqual(["ws-x"]);
  });

  it("(b) a broadcast for a session held by ws-x notifies only ws-x", () => {
    const windows = fakeWindows({ main: { sessions: ["b0"] }, "ws-x": { sessions: ["b1"] } });
    expect(notifiers("b1", windows)).toEqual(["ws-x"]);
  });

  it("(c) a broadcast for a session no window holds notifies only main", () => {
    const windows = fakeWindows({ main: {}, "ws-x": { sessions: ["b1"] } });
    expect(notifiers("b-unknown", windows)).toEqual(["main"]);
  });

  it("(d) keeps single-window behavior: a lone window notifies for its own events", () => {
    const [main] = fakeWindows({ main: { sessions: ["b1"] } });
    expect(notifiers("b1", [main])).toEqual(["main"]);
    resetNotificationLeaderForTests();
    expect(shouldThisWindowNotifyFor("b1", true)).toBe(true);
    startWindowFocusBroadcast();
    publishWindowFocus(true);
    expect(shouldThisWindowNotifyFor("b1", true)).toBe(true);
    expect(shouldThisWindowNotifyFor("b-unknown", false)).toBe(true);
    resetNotificationLeaderForTests();
  });

  it("forgets a closed window's claims so main covers its sessions again", () => {
    const tracker = new SessionClaimTracker("main");
    tracker.apply({ label: "ws-x", backendSessionIds: ["b1"] });
    tracker.apply({ label: "main", backendSessionIds: ["b2"] });
    tracker.apply({ label: "../evil", backendSessionIds: ["b3"] });
    expect(tracker.isClaimedByOtherWindow("b1")).toBe(true);
    expect(tracker.isClaimedByOtherWindow("b2")).toBe(false);
    expect(tracker.isClaimedByOtherWindow("b3")).toBe(false);
    tracker.forget("ws-x");
    expect(tracker.isClaimedByOtherWindow("b1")).toBe(false);
  });
});

describe("app state leader", () => {
  it("gives leadership to the focused window, else the primary window", () => {
    expect(isAppStateLeader({ selfFocused: true, anyAppWindowFocused: true, isPrimary: false })).toBe(true);
    expect(isAppStateLeader({ selfFocused: false, anyAppWindowFocused: true, isPrimary: true })).toBe(false);
    expect(isAppStateLeader({ selfFocused: false, anyAppWindowFocused: false, isPrimary: true })).toBe(true);
    expect(isAppStateLeader({ selfFocused: false, anyAppWindowFocused: false, isPrimary: false })).toBe(false);
  });

  it("elects exactly one leader across two windows for every focus combination", () => {
    for (const focused of [null, "main", "ws-test"] as const) {
      const main = new WindowFocusTracker("main");
      const secondary = new WindowFocusTracker("ws-test");
      for (const tracker of [main, secondary]) {
        if (focused) tracker.apply({ label: focused, focused: true });
      }
      const leaders = [main, secondary].filter((tracker) => isAppStateLeader({
        selfFocused: tracker.isSelfFocused(),
        anyAppWindowFocused: tracker.isAnyFocused(),
        isPrimary: tracker.selfLabel === "main",
      }));
      expect(leaders.map((tracker) => tracker.selfLabel)).toEqual([focused ?? "main"]);
    }
  });

  it("tracks focus broadcasts and ignores malformed payloads", () => {
    const tracker = new WindowFocusTracker("main");
    const changed = vi.fn();
    tracker.subscribe(changed);
    tracker.apply({ label: "ws-a", focused: true });
    tracker.apply({ label: "ws-a", focused: true });
    tracker.apply({ label: "../evil", focused: true });
    tracker.apply({ label: "ws-b" });
    tracker.apply(null);
    expect(tracker.isAnyFocused()).toBe(true);
    expect(tracker.isSelfFocused()).toBe(false);
    expect(changed).toHaveBeenCalledOnce();
    tracker.forget("ws-a");
    expect(tracker.isAnyFocused()).toBe(false);
  });
});

function makeInboxItem(overrides: Partial<UnifiedInboxItem> & { key: string }): UnifiedInboxItem {
  return {
    kind: "question",
    sessionRef: overrides.key,
    backendSessionId: "b1",
    workspaceId: "ws-1",
    sessionId: "sess-1",
    tabId: "tab-1",
    worktreePath: "/repo/main",
    title: "Session",
    locationLabel: "repo / main",
    hostLabel: null,
    reason: "Waiting for answer",
    returnAtMs: 100,
    episodeId: "ep-1",
    promptId: null,
    decision: null,
    ...overrides,
  };
}

describe("multi-window attention union", () => {
  it("unions overlapping sessionRef across two windows as count 1 (never 2) and distinct sessions as 2", () => {
    const nowMs = 100_000;
    const shared = makeInboxItem({ key: "local:shared", sessionRef: "local:shared", title: "Shared waiting" });
    publishWindowAttentionItems([shared], { windowId: "ws-a", nowMs });
    publishWindowAttentionItems([shared], { windowId: "ws-b", nowMs });

    expect(readPeerWindowAttentionItems({ selfWindowId: "main", nowMs })).toHaveLength(1);

    const distinct = makeInboxItem({ key: "local:other", sessionRef: "local:other", backendSessionId: "b2", title: "Other waiting" });
    publishWindowAttentionItems([distinct], { windowId: "ws-b", nowMs });

    const unioned = readPeerWindowAttentionItems({ selfWindowId: "main", nowMs });
    expect(unioned.map((item) => item.key).sort()).toEqual(["local:other", "local:shared"]);

    publishWindowAttentionItems([], { windowId: "ws-a", nowMs });
    const onlyB = readPeerWindowAttentionItems({ selfWindowId: "main", nowMs });
    expect(onlyB).toHaveLength(1);
    expect(onlyB[0]?.key).toBe("local:other");

    publishWindowAttentionItems([shared, distinct], { windowId: "ws-b", nowMs });
    const allLive = readPeerWindowAttentionItems({ selfWindowId: "main", nowMs });
    expect(allLive.map((item) => item.key).sort()).toEqual(["local:other", "local:shared"]);
  });

  it("evicts stale peer windows whose heartbeat exceeds 15_000 ms", () => {
    const t0 = 50_000;
    const itemA = makeInboxItem({ key: "local:s1", sessionRef: "local:s1" });
    const itemB = makeInboxItem({ key: "local:s2", sessionRef: "local:s2" });

    publishWindowAttentionItems([itemA], { windowId: "ws-stale", nowMs: t0 });
    publishWindowAttentionItems([itemB], { windowId: "ws-fresh", nowMs: t0 + 10_000 });

    const checkAt = t0 + WINDOW_ATTENTION_STALE_MS + 1;
    const items = readPeerWindowAttentionItems({ selfWindowId: "main", nowMs: checkAt });
    expect(items.map((item) => item.key)).toEqual(["local:s2"]);
  });

  it("removes a window's attention record immediately on beforeunload and pagehide", () => {
    const nowMs = 80_000;
    const listener = vi.fn();
    const unsubscribe = subscribePeerWindowAttentionItems(listener);

    publishWindowAttentionItems([makeInboxItem({ key: "local:main-only", sessionRef: "local:main-only" })], { nowMs });
    expect(readPeerWindowAttentionItems({ selfWindowId: null, nowMs })).toHaveLength(1);

    window.dispatchEvent(new Event("beforeunload"));
    expect(readPeerWindowAttentionItems({ selfWindowId: null, nowMs })).toEqual([]);

    publishWindowAttentionItems([makeInboxItem({ key: "local:main-again", sessionRef: "local:main-again" })], { nowMs });
    expect(readPeerWindowAttentionItems({ selfWindowId: null, nowMs })).toHaveLength(1);

    window.dispatchEvent(new Event("pagehide"));
    expect(readPeerWindowAttentionItems({ selfWindowId: null, nowMs })).toEqual([]);

    publishWindowAttentionItems([makeInboxItem({ key: "local:peer", sessionRef: "local:peer" })], { windowId: "ws-peer", nowMs });
    expect(listener).toHaveBeenCalled();
    expect(readPeerWindowAttentionItems({ selfWindowId: "main", nowMs })).toHaveLength(1);
    unsubscribe();
  });

  it("suppresses redundant self broadcasts, self storage echoes, and unchanged peer heartbeats", () => {
    const listener = vi.fn();
    const unsubscribe = subscribePeerWindowAttentionItems(listener);
    const v0 = getPeerWindowAttentionVersion();
    const item = makeInboxItem({ key: "local:s1", sessionRef: "local:s1" });

    // Publishing for self never bumps peer version or notifies peer listeners.
    publishWindowAttentionItems([item]);
    expect(listener).not.toHaveBeenCalled();
    expect(getPeerWindowAttentionVersion()).toBe(v0);

    // Identical self re-publish does not write localStorage again.
    const storageTarget = Object.getPrototypeOf(localStorage) === Object.prototype ? localStorage : Storage.prototype;
    const setItemSpy = vi.spyOn(storageTarget, "setItem");
    publishWindowAttentionItems([{ ...item }]);
    expect(setItemSpy).not.toHaveBeenCalled();
    expect(listener).not.toHaveBeenCalled();
    expect(getPeerWindowAttentionVersion()).toBe(v0);

    // Self storage event is ignored.
    window.dispatchEvent(new StorageEvent("storage", {
      key: `${WINDOW_ATTENTION_STORAGE_PREFIX}main`,
      newValue: JSON.stringify({ windowId: "main", updatedAtMs: 1000, items: [item] }),
    }));
    expect(listener).not.toHaveBeenCalled();
    expect(getPeerWindowAttentionVersion()).toBe(v0);

    // Peer first non-empty publish notifies once; subsequent heartbeat with identical items does not.
    const peerItem = makeInboxItem({ key: "local:p1", sessionRef: "local:p1" });
    publishWindowAttentionItems([peerItem], { windowId: "ws-peer", nowMs: 1_000 });
    expect(listener).toHaveBeenCalledTimes(1);
    const v1 = getPeerWindowAttentionVersion();
    expect(v1).toBe(v0 + 1);

    publishWindowAttentionItems([{ ...peerItem }], { windowId: "ws-peer", nowMs: 6_000 });
    expect(listener).toHaveBeenCalledTimes(1);
    expect(getPeerWindowAttentionVersion()).toBe(v1);

    // Storage event echoing the same peer items only updates freshness without re-notifying.
    window.dispatchEvent(new StorageEvent("storage", {
      key: `${WINDOW_ATTENTION_STORAGE_PREFIX}ws-peer`,
      newValue: JSON.stringify({ windowId: "ws-peer", updatedAtMs: 11_000, items: [peerItem] }),
    }));
    expect(listener).toHaveBeenCalledTimes(1);
    expect(getPeerWindowAttentionVersion()).toBe(v1);

    unsubscribe();
  });

  it("stops the sweep timer once all published attention records are removed so runAllTimers terminates", () => {
    vi.useFakeTimers();
    try {
      const unsubscribe = subscribePeerWindowAttentionItems(() => undefined);
      publishWindowAttentionItems([makeInboxItem({ key: "local:tmp", sessionRef: "local:tmp" })], { nowMs: 1_000 });
      removeWindowAttentionItems("main");
      vi.runAllTimers();
      unsubscribe();
    } finally {
      vi.useRealTimers();
    }
  });
});

describe("hidden publisher staleness", () => {
  it("tolerates a throttled heartbeat from a hidden window but still expires it", () => {
    const record = { windowId: "ws-hidden", updatedAtMs: 0, items: [] };
    expect(isAttentionRecordStale(record, WINDOW_ATTENTION_STALE_MS + 1)).toBe(true);
    const hidden = { ...record, hidden: true };
    expect(isAttentionRecordStale(hidden, 61_000)).toBe(false);
    expect(isAttentionRecordStale(hidden, WINDOW_ATTENTION_HIDDEN_STALE_MS + 1)).toBe(true);
  });
});
