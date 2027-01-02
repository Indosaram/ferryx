import { act, cleanup, renderHook } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { attentionBySessionIdOf, isPairedSessionStale } from "./supervisorPanel/sessionAttention";
import { emptyPanelSnapshot } from "./supervisorPanel/emptySnapshot";
import { panelSnapshotFixture } from "./supervisorPanel/fixtures";
import type { FleetSession, PanelEvent, PanelSnapshot } from "./supervisorPanel/contract";
import { usePanelAttention } from "./supervisorPanel/usePanelAttention";
import { usePanelDecisionCount } from "./supervisorPanel/usePanelDecisionCount";
import {
  applySessionStatusEvent, configureSessionStatusStoreSourceForTests,
  effectiveSessionAttentionGroup, getSessionStatusSnapshot, isEpisodeOptimisticallyAcked,
  recordOptimisticAck, resetSessionStatusStoreForTests, startSessionStatusStore,
} from "./sessionStatusStore";

const baseAxes = {
  demand: "none" as const,
  activity: "stopped" as const,
  completion: "none" as const,
  read: "unread" as const,
  ownership: "owner" as const,
};

function session(ref: string, extra: Partial<FleetSession> = {}): FleetSession {
  return { ...panelSnapshotFixture.sessions[0], sessionRef: ref, updatedAtMs: 100, ...extra };
}

function source(load = vi.fn<() => Promise<PanelSnapshot>>(async () => ({ ...emptyPanelSnapshot(), setupRequired: false }))) {
  let handler!: (event: PanelEvent) => void;
  const subscribe = vi.fn(async (next: typeof handler) => { handler = next; return vi.fn(); });
  const reachability = vi.fn(() => vi.fn());
  configureSessionStatusStoreSourceForTests({ load, subscribe, subscribeReachability: reachability });
  return { load, subscribe, reachability, emit: (event: PanelEvent) => handler(event) };
}

afterEach(() => {
  cleanup();
  resetSessionStatusStoreForTests();
  vi.useRealTimers();
});

describe("sessionStatusStore", () => {
  it("shares one subscription and removes sessions and decisions for every consumer", async () => {
    const transport = source();
    const hooks = renderHook(() => ({ attention: usePanelAttention(), count: usePanelDecisionCount() }));
    await act(async () => { await startSessionStatusStore(); });
    expect(transport.subscribe).toHaveBeenCalledTimes(1);
    expect(transport.reachability).toHaveBeenCalledTimes(1);
    expect(transport.load).toHaveBeenCalledTimes(1);
    const row = session("local:s1", { attention: { axes: { ...baseAxes, demand: "question" }, group: "needsYou" } });
    const decision = { ...panelSnapshotFixture.decisions[0], sessionRef: row.sessionRef };
    act(() => {
      transport.emit({ type: "panel.session", session: row });
      transport.emit({ type: "panel.decision", sessionRef: row.sessionRef, decision });
    });
    expect(hooks.result.current.attention.s1.group).toBe("needsYou");
    expect(hooks.result.current.count).toBe(1);
    expect(getSessionStatusSnapshot().sessionsByBackendId.get("s1")?.attention?.group).toBe("needsYou");
    act(() => transport.emit({ type: "panel.sessionRemoved", sessionRef: row.sessionRef }));
    expect(hooks.result.current.attention.s1).toBeUndefined();
    expect(hooks.result.current.count).toBe(0);
    expect(getSessionStatusSnapshot().sessionsByBackendId.get("s1")).toBeUndefined();
    expect(getSessionStatusSnapshot().decisions).toEqual([]);
  });

  it("does not resurrect removed sessions or acknowledged episodes from a pending snapshot", async () => {
    let resolve!: (value: PanelSnapshot) => void;
    source(vi.fn(() => new Promise<PanelSnapshot>((done) => { resolve = done; })));
    const started = startSessionStatusStore();
    // The store subscribes before issuing its snapshot read.
    await Promise.resolve();
    applySessionStatusEvent({ type: "panel.sessionRemoved", sessionRef: "local:s1" });
    recordOptimisticAck("local:s2", "done:100");
    resolve({ ...emptyPanelSnapshot(), sessions: [session("local:s1"), session("local:s2", {
      episodeId: "done:100", attention: { axes: { ...baseAxes, completion: "reported" }, group: "unread" },
    })] });
    await started;
    expect(getSessionStatusSnapshot().sessionsByRef.has("local:s1")).toBe(false);
    expect(getSessionStatusSnapshot().sessionsByRef.get("local:s2")?.attention?.group).toBe("seen");
    expect(isEpisodeOptimisticallyAcked("local:s2", "done:100", null)).toBe(true);
  });

  it("coalesces resync bursts and backs off failures", async () => {
    vi.useFakeTimers();
    const transport = source();
    await startSessionStatusStore();
    for (let i = 0; i < 10; i++) transport.emit({ type: "panel.resync", reason: "gap" });
    expect(transport.load).toHaveBeenCalledTimes(1);
    await vi.advanceTimersByTimeAsync(1000);
    expect(transport.load).toHaveBeenCalledTimes(2);
    transport.load.mockRejectedValue(new Error("offline"));
    transport.emit({ type: "panel.resync", reason: "gap" });
    await vi.advanceTimersByTimeAsync(1000);
    expect(transport.load.mock.calls.length).toBeLessThanOrEqual(3);
    await vi.advanceTimersByTimeAsync(30_000);
    expect(transport.load.mock.calls.length).toBeLessThan(10);
  });

  it("throttles full-panel refetches while the hub reports setupRequired", async () => {
    vi.useFakeTimers();
    const transport = source(vi.fn(async () => ({ ...emptyPanelSnapshot(), setupRequired: true })));
    await startSessionStatusStore();
    expect(transport.load).toHaveBeenCalledTimes(1);
    const burst = (from: number) => {
      for (let i = 0; i < 50; i++) {
        transport.emit({ type: "panel.session", session: session("local:s1", { updatedAtMs: from + i }) });
      }
    };
    // The first event after a setupRequired snapshot reads at once.
    burst(100);
    expect(transport.load).toHaveBeenCalledTimes(2);
    await vi.advanceTimersByTimeAsync(0);
    // Later events inside the window share one deferred read at its end.
    burst(200);
    burst(300);
    expect(transport.load).toHaveBeenCalledTimes(2);
    await vi.advanceTimersByTimeAsync(4000);
    expect(transport.load).toHaveBeenCalledTimes(2);
    await vi.advanceTimersByTimeAsync(1000);
    expect(transport.load).toHaveBeenCalledTimes(3);
    burst(400);
    await vi.advanceTimersByTimeAsync(4000);
    expect(transport.load).toHaveBeenCalledTimes(3);
    await vi.advanceTimersByTimeAsync(1000);
    expect(transport.load).toHaveBeenCalledTimes(4);
  });

  it("expires live working leases to seen, never to unread", async () => {
    vi.useFakeTimers();
    vi.setSystemTime(1000);
    source();
    await startSessionStatusStore();
    applySessionStatusEvent({ type: "panel.session", session: session("local:s1", {
      hostId: "local", state: "working", leaseExpiresAtMs: 2000,
      attention: { axes: { ...baseAxes, activity: "working" }, group: "working" },
    }) });
    expect(getSessionStatusSnapshot().sessions[0].attention?.group).toBe("working");
    expect(vi.getTimerCount()).toBe(1);
    await vi.advanceTimersByTimeAsync(1001);
    expect(getSessionStatusSnapshot().sessions[0].attention?.group).toBe("seen");
    expect(vi.getTimerCount()).toBe(0);
  });

  it("judges paired sessions by the watcher's stale flag only, local ones by their lease", () => {
    const working = { axes: { ...baseAxes, activity: "working" as const }, group: "working" as const };
    const pairedFresh = session("studio:s1", { hostId: "studio", state: "working", stale: false, attention: working });
    const pairedStale = { ...pairedFresh, stale: true };
    const pairedExpired = { ...pairedFresh, leaseExpiresAtMs: 1 };
    const localExpired = session("local:s1", { hostId: "local", state: "working", leaseExpiresAtMs: 1, attention: working });

    expect(effectiveSessionAttentionGroup(pairedFresh, 10_000)).toBe("working");
    expect(isPairedSessionStale(pairedFresh)).toBe(false);
    // Stale keeps the last group; the row draws it as stale.
    expect(effectiveSessionAttentionGroup(pairedStale, 10_000)).toBe("working");
    expect(isPairedSessionStale(pairedStale)).toBe(true);
    // A paired host's clock may skew: its expired lease alone never ends the work.
    expect(effectiveSessionAttentionGroup(pairedExpired, 10_000)).toBe("working");
    expect(effectiveSessionAttentionGroup(localExpired, 10_000)).toBe("seen");
    expect(isPairedSessionStale({ ...localExpired, stale: true })).toBe(false);
    // The pane overlay reads the same judgment.
    expect(attentionBySessionIdOf([pairedStale]).s1.stale).toBe(true);
    expect(attentionBySessionIdOf([pairedFresh]).s1.stale).toBeUndefined();
    expect(attentionBySessionIdOf([{ ...localExpired, stale: true }]).s1.stale).toBeUndefined();
  });

  it("returns a stale paired session to live on its next fresh frame and ignores a late stale one", async () => {
    vi.useFakeTimers();
    vi.setSystemTime(10_000);
    source();
    await startSessionStatusStore();
    const working = { axes: { ...baseAxes, activity: "working" as const }, group: "working" as const };
    const stale = session("studio:s1", {
      hostId: "studio", state: "working", stale: true, leaseExpiresAtMs: 5_000, updatedAtMs: 100, attention: working,
    });
    applySessionStatusEvent({ type: "panel.session", session: stale });
    const first = getSessionStatusSnapshot().sessionsByRef.get("studio:s1")!;
    expect(first.attention?.group).toBe("working");
    expect(isPairedSessionStale(first)).toBe(true);
    // No lease timer for a paired session: its expiry is never read.
    expect(vi.getTimerCount()).toBe(0);

    applySessionStatusEvent({ type: "panel.session", session: { ...stale, stale: false, updatedAtMs: 200 } });
    const fresh = getSessionStatusSnapshot().sessionsByRef.get("studio:s1")!;
    expect(isPairedSessionStale(fresh)).toBe(false);
    expect(effectiveSessionAttentionGroup(fresh)).toBe("working");

    applySessionStatusEvent({ type: "panel.session", session: stale });
    expect(isPairedSessionStale(getSessionStatusSnapshot().sessionsByRef.get("studio:s1")!)).toBe(false);
  });

  it("never suppresses a live working transition that retains the prior acknowledged episodeId (F2-B1)", async () => {
    source();
    await startSessionStatusStore();
    applySessionStatusEvent({ type: "panel.session", session: session("local:s1", {
      state: "idle",
      pendingPrompt: null,
      episodeId: "done:100",
      completedAtMs: 100,
      updatedAtMs: 100,
      attention: { axes: { ...baseAxes, completion: "reported", read: "unread" }, group: "unread" },
    }) });
    recordOptimisticAck("local:s1", "done:100");
    expect(getSessionStatusSnapshot().sessionsByRef.get("local:s1")?.attention?.group).toBe("seen");

    applySessionStatusEvent({ type: "panel.session", session: session("local:s1", {
      state: "working",
      pendingPrompt: null,
      episodeId: "done:100",
      completedAtMs: null,
      updatedAtMs: 200,
      attention: { axes: { ...baseAxes, activity: "working", read: "read" }, group: "working" },
    }) });
    const live = getSessionStatusSnapshot().sessionsByRef.get("local:s1")!;
    expect(live.attention?.group).toBe("working");
    expect(effectiveSessionAttentionGroup(live)).toBe("working");

    // Next completion gets a new episodeId and surfaces as unread.
    applySessionStatusEvent({ type: "panel.session", session: session("local:s1", {
      state: "idle",
      pendingPrompt: null,
      episodeId: "done:200",
      completedAtMs: 300,
      updatedAtMs: 300,
      attention: { axes: { ...baseAxes, completion: "reported", read: "unread" }, group: "unread" },
    }) });
    const next = getSessionStatusSnapshot().sessionsByRef.get("local:s1")!;
    expect(next.attention?.group).toBe("unread");
    expect(effectiveSessionAttentionGroup(next)).toBe("unread");
  });

  it("clears legacy null/null dismissals when a paired peer transitions back to working (F2-B1)", async () => {
    source();
    await startSessionStatusStore();
    applySessionStatusEvent({ type: "panel.session", session: session("legacy:s1", {
      state: "idle",
      pendingPrompt: null,
      episodeId: null,
      completedAtMs: 100,
      lastSeenAtMs: null,
      updatedAtMs: 100,
      attention: undefined,
    }) });
    recordOptimisticAck("legacy:s1", null, null);
    expect(getSessionStatusSnapshot().sessionsByRef.get("legacy:s1")?.attention?.group).toBe("seen");

    applySessionStatusEvent({ type: "panel.session", session: session("legacy:s1", {
      state: "working",
      pendingPrompt: null,
      episodeId: null,
      completedAtMs: null,
      updatedAtMs: 200,
      attention: undefined,
    }) });
    const working = getSessionStatusSnapshot().sessionsByRef.get("legacy:s1")!;
    expect(effectiveSessionAttentionGroup(working)).toBe("working");
    expect(working.attention?.group).not.toBe("seen");

    applySessionStatusEvent({ type: "panel.session", session: session("legacy:s1", {
      state: "idle",
      pendingPrompt: null,
      episodeId: null,
      completedAtMs: 300,
      lastSeenAtMs: null,
      updatedAtMs: 300,
      attention: undefined,
    }) });
    const nextDone = getSessionStatusSnapshot().sessionsByRef.get("legacy:s1")!;
    expect(effectiveSessionAttentionGroup(nextDone)).toBe("unread");
  });

  it("ignores a panel.session frame that carries no session payload (holder presence hint)", async () => {
    const transport = source();
    const hooks = renderHook(() => usePanelAttention());
    await act(async () => { await startSessionStatusStore(); });
    // A holder announces a paired machine's pane with only its ref; no snapshot row may appear.
    expect(() => transport.emit({ type: "panel.session" } as PanelEvent)).not.toThrow();
    expect(getSessionStatusSnapshot().sessionsByRef.has("air-on-pro:a1")).toBe(false);
    expect(hooks.result.current["air-on-pro:a1"]).toBeUndefined();
  });

  it("keeps daemon-acknowledged and optimistically acked error/failed sessions in seen (F2-B2)", async () => {
    source();
    await startSessionStatusStore();
    const daemonAckedFailed = session("local:err-daemon", {
      state: "idle",
      pendingPrompt: null,
      outcome: "error",
      health: { type: "failed", reason: "Process crashed mid-turn" },
      episodeId: "err:1",
      completedAtMs: 150,
      lastSeenAtMs: null,
      updatedAtMs: 150,
      attention: {
        axes: { ...baseAxes, demand: "error", completion: "reported", read: "read" },
        group: "seen",
      },
    });
    expect(effectiveSessionAttentionGroup(daemonAckedFailed)).toBe("seen");

    const unackedFailed = session("local:err-optimistic", {
      state: "idle",
      pendingPrompt: null,
      outcome: "error",
      health: { type: "failed", reason: "Process crashed mid-turn" },
      episodeId: "err:2",
      completedAtMs: 200,
      lastSeenAtMs: null,
      updatedAtMs: 200,
      attention: {
        axes: { ...baseAxes, demand: "error", completion: "reported", read: "unread" },
        group: "needsYou",
      },
    });
    applySessionStatusEvent({ type: "panel.session", session: unackedFailed });
    expect(effectiveSessionAttentionGroup(getSessionStatusSnapshot().sessionsByRef.get("local:err-optimistic")!)).toBe("needsYou");

    recordOptimisticAck("local:err-optimistic", "err:2");
    const acked = getSessionStatusSnapshot().sessionsByRef.get("local:err-optimistic")!;
    expect(acked.attention?.group).toBe("seen");
    expect(acked.attention?.axes.read).toBe("read");
    expect(effectiveSessionAttentionGroup(acked)).toBe("seen");
  });
});
