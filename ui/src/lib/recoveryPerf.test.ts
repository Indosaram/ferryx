import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { switchDebug } from "./switchDebug";
import {
  noteAck,
  noteRecovery,
  RECOVERY_PERF_EVENT,
  RECOVERY_PERF_INTERVAL_MS,
  resetRecoveryPerfForTest,
} from "./recoveryPerf";

vi.mock("./switchDebug", () => ({ switchDebug: vi.fn() }));

describe("recoveryPerf", () => {
  beforeEach(() => {
    vi.useFakeTimers();
    vi.mocked(switchDebug).mockClear();
    resetRecoveryPerfForTest();
  });

  afterEach(() => {
    resetRecoveryPerfForTest();
    vi.useRealTimers();
  });

  it("writes one summary per window with per-session counts", () => {
    noteRecovery("sess-a", "attempt");
    noteRecovery("sess-a", "probe", { state: "disconnected", failureKind: "transport" });
    noteRecovery("sess-a", "rearm");
    noteRecovery("sess-a", "attempt");
    noteRecovery("sess-a", "probe", { state: "connected" });
    noteRecovery("sess-b", "attempt");
    noteAck("sess-b", "sent");
    noteAck("sess-b", "error", "TIMEOUT");
    noteAck("sess-b", "error", "TIMEOUT");

    vi.advanceTimersByTime(RECOVERY_PERF_INTERVAL_MS - 1);
    expect(switchDebug).not.toHaveBeenCalled();
    vi.advanceTimersByTime(1);

    expect(switchDebug).toHaveBeenCalledTimes(1);
    expect(switchDebug).toHaveBeenCalledWith(RECOVERY_PERF_EVENT, {
      intervalMs: RECOVERY_PERF_INTERVAL_MS,
      sessions: [
        {
          backendSessionId: "sess-a",
          attempt: 2,
          rearm: 1,
          probe: 2,
          paused: 0,
          resumed: 0,
          lastState: "connected",
          lastFailureKind: "transport",
        },
        {
          backendSessionId: "sess-b",
          attempt: 1,
          rearm: 0,
          probe: 0,
          paused: 0,
          resumed: 0,
          lastState: null,
          lastFailureKind: null,
        },
      ],
      acks: [{ backendSessionId: "sess-b", sent: 1, skipped: 0, ok: 0, error: 2, codes: [{ code: "TIMEOUT", count: 2 }] }],
      truncated: false,
    });
  });

  it("lists at most 16 sessions and keeps the record under the desktop sink's 4096-byte entry cap", () => {
    for (let index = 0; index < 20; index += 1) {
      const id = `0b8f3c2e-9a41-4d7e-8c1f-${String(index).padStart(12, "0")}`;
      for (let n = 0; n <= index; n += 1) noteRecovery(id, "attempt", { state: "disconnected", failureKind: "transport" });
      noteAck(id, "error", "TIMEOUT");
    }
    vi.advanceTimersByTime(RECOVERY_PERF_INTERVAL_MS);

    const details = vi.mocked(switchDebug).mock.calls[0]?.[1] as {
      sessions: Array<{ backendSessionId: string; attempt: number }>;
      acks: unknown[];
      truncated: boolean;
    };
    expect(details.sessions.length).toBeGreaterThan(0);
    expect(details.sessions.length).toBeLessThanOrEqual(16);
    expect(details.acks.length).toBeLessThanOrEqual(16);
    expect(details.sessions[0]).toMatchObject({ backendSessionId: "0b8f3c2e-9a41-4d7e-8c1f-000000000019", attempt: 20 });
    expect(details.truncated).toBe(true);
    expect(JSON.stringify({ event: RECOVERY_PERF_EVENT, runId: "r".repeat(36), sequence: 1, wallTimeMs: Date.now(), details }).length).toBeLessThan(4096);
  });

  it("writes nothing for an empty window and stops its timer", () => {
    noteRecovery("sess-a", "attempt");
    vi.advanceTimersByTime(RECOVERY_PERF_INTERVAL_MS);
    expect(switchDebug).toHaveBeenCalledTimes(1);

    vi.advanceTimersByTime(RECOVERY_PERF_INTERVAL_MS);
    expect(switchDebug).toHaveBeenCalledTimes(1);
    expect(vi.getTimerCount()).toBe(0);

    vi.advanceTimersByTime(RECOVERY_PERF_INTERVAL_MS * 3);
    expect(switchDebug).toHaveBeenCalledTimes(1);
  });

  it("writes nothing when nothing was noted", () => {
    vi.advanceTimersByTime(RECOVERY_PERF_INTERVAL_MS * 2);
    expect(switchDebug).not.toHaveBeenCalled();
    expect(vi.getTimerCount()).toBe(0);
  });
});
