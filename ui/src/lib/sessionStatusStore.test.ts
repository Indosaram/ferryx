import { act, cleanup, renderHook } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { getDaemonAttention, resetDaemonAttentionForTest, startDaemonAttentionFeed } from "./attentionFeed";
import { emptyPanelSnapshot } from "./supervisorPanel/emptySnapshot";
import { panelSnapshotFixture } from "./supervisorPanel/fixtures";
import type { FleetSession, PanelEvent, PanelSnapshot } from "./supervisorPanel/contract";
import { usePanelAttention } from "./supervisorPanel/usePanelAttention";
import { usePanelDecisionCount } from "./supervisorPanel/usePanelDecisionCount";
import {
  applySessionStatusEvent, configureSessionStatusStoreSourceForTests,
  getSessionStatusSnapshot, isEpisodeOptimisticallyAcked, recordOptimisticAck,
  resetSessionStatusStoreForTests, startSessionStatusStore,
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
  resetDaemonAttentionForTest();
  resetSessionStatusStoreForTests();
  vi.useRealTimers();
});

describe("sessionStatusStore", () => {
  it("shares one subscription and removes sessions and decisions for every consumer", async () => {
    const transport = source();
    const hooks = renderHook(() => ({ attention: usePanelAttention(), count: usePanelDecisionCount() }));
    await act(async () => { await startDaemonAttentionFeed(); });
    expect(transport.subscribe).toHaveBeenCalledTimes(1);
    expect(transport.reachability).toHaveBeenCalledTimes(1);
    expect(transport.load).toHaveBeenCalledTimes(1);
    const row = session("local:s1", { attention: { axes: { ...baseAxes, demand: "explicit" }, group: "needsYou" } });
    const decision = { ...panelSnapshotFixture.decisions[0], sessionRef: row.sessionRef };
    act(() => {
      transport.emit({ type: "panel.session", session: row });
      transport.emit({ type: "panel.decision", sessionRef: row.sessionRef, decision });
    });
    expect(hooks.result.current.attention.s1.group).toBe("needsYou");
    expect(hooks.result.current.count).toBe(1);
    expect(getDaemonAttention("s1")?.group).toBe("needsYou");
    act(() => transport.emit({ type: "panel.sessionRemoved", sessionRef: row.sessionRef }));
    expect(hooks.result.current.attention.s1).toBeUndefined();
    expect(hooks.result.current.count).toBe(0);
    expect(getDaemonAttention("s1")).toBeUndefined();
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
      episodeId: "done:100", attention: { axes: { ...baseAxes, completion: "completed" }, group: "unread" },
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

  it("expires live working leases to seen, never to unread", async () => {
    vi.useFakeTimers();
    vi.setSystemTime(1000);
    source();
    await startSessionStatusStore();
    applySessionStatusEvent({ type: "panel.session", session: session("local:s1", {
      state: "working", leaseExpiresAtMs: 2000,
      attention: { axes: { ...baseAxes, activity: "working" }, group: "working" },
    }) });
    expect(getSessionStatusSnapshot().sessions[0].attention?.group).toBe("working");
    expect(vi.getTimerCount()).toBe(1);
    await vi.advanceTimersByTimeAsync(1001);
    expect(getSessionStatusSnapshot().sessions[0].attention?.group).toBe("seen");
    expect(vi.getTimerCount()).toBe(0);
  });
});
