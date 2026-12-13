import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { acknowledgeOutcomeOnce, agentOutcomeKey, localOutcomeAckKey, resetAgentOutcomeAcksForTest } from "./agentOutcomeAck";
import { noteAck } from "./recoveryPerf";
import { acknowledgeAgentOutcome } from "./tauri";

vi.mock("./recoveryPerf", () => ({ noteAck: vi.fn() }));
vi.mock("./tauri", () => ({
  acknowledgeAgentOutcome: vi.fn(),
  isStructuredIpcError: (error: unknown) =>
    typeof error === "object" && error !== null && typeof (error as { code?: unknown }).code === "string",
}));

const ack = vi.mocked(acknowledgeAgentOutcome);
const transient = { code: "DAEMON_UNAVAILABLE", message: "daemon restarting", details: {} };

describe("agentOutcomeKey", () => {
  it("prefers the episode, falls back to outcome and completion time, else null", () => {
    expect(agentOutcomeKey({ episodeId: "ep-1", outcome: "done", completedAtMs: 5 })).toBe("ep-1");
    expect(agentOutcomeKey({ episodeId: null, outcome: "done", completedAtMs: 5 })).toBe("done:5");
    expect(agentOutcomeKey({ outcome: "error", completedAtMs: 0 })).toBe("error:0");
    expect(agentOutcomeKey({ outcome: "done" })).toBeNull();
    expect(agentOutcomeKey({ completedAtMs: 5 })).toBeNull();
    expect(agentOutcomeKey({})).toBeNull();
  });
});

describe("localOutcomeAckKey", () => {
  it("keys an unseen keyless activity locally and nothing for working or absent activity", () => {
    const base = { title: "agent", isAgent: true } as const;
    expect(localOutcomeAckKey({ ...base, state: "done", episodeAtMs: 9 })).toBe("local:done::9");
    expect(localOutcomeAckKey({ ...base, state: "waiting" })).toBe("local:waiting::");
    expect(localOutcomeAckKey({ ...base, state: "working", failed: true })).toBe("local:working::");
    expect(localOutcomeAckKey({ ...base, state: "working" })).toBeNull();
    expect(localOutcomeAckKey(undefined)).toBeNull();
  });
});

describe("acknowledgeOutcomeOnce", () => {
  beforeEach(() => {
    vi.useFakeTimers();
    resetAgentOutcomeAcksForTest();
    ack.mockReset().mockResolvedValue(undefined);
    vi.mocked(noteAck).mockClear();
  });

  afterEach(() => {
    resetAgentOutcomeAcksForTest();
    vi.useRealTimers();
  });

  it("sends 100 calls for one outcome once and a new outcome once more", async () => {
    for (let i = 0; i < 100; i += 1) acknowledgeOutcomeOnce("backend-1", "ep-1", "ep-1");
    await vi.runAllTimersAsync();
    expect(ack).toHaveBeenCalledTimes(1);
    expect(ack).toHaveBeenCalledWith("backend-1", "ep-1");
    expect(vi.mocked(noteAck).mock.calls.filter(([, result]) => result === "skipped")).toHaveLength(99);
    expect(noteAck).toHaveBeenCalledWith("backend-1", "ok");

    acknowledgeOutcomeOnce("backend-1", "ep-2", "ep-2");
    acknowledgeOutcomeOnce("backend-1", "ep-2", "ep-2");
    await vi.runAllTimersAsync();
    expect(ack).toHaveBeenCalledTimes(2);
    expect(ack).toHaveBeenLastCalledWith("backend-1", "ep-2");
  });

  it("sends interleaved App and pane calls for one outcome at most twice", async () => {
    const appKey = agentOutcomeKey({ episodeId: "ep-7", outcome: "done", completedAtMs: 70 });
    const paneKey = agentOutcomeKey({ outcome: "done", completedAtMs: 70 });
    for (let i = 0; i < 20; i += 1) {
      acknowledgeOutcomeOnce("backend-1", appKey, "ep-7");
      acknowledgeOutcomeOnce("backend-1", paneKey);
      await vi.runAllTimersAsync();
    }
    expect(ack.mock.calls).toEqual([["backend-1", "ep-7"], ["backend-1", undefined]]);
  });

  it("keys sessions separately", async () => {
    acknowledgeOutcomeOnce("backend-1", "done:1");
    acknowledgeOutcomeOnce("backend-2", "done:1");
    await vi.runAllTimersAsync();
    expect(ack.mock.calls.map(([id]) => id)).toEqual(["backend-1", "backend-2"]);
  });

  it("retries a transient error at 2, 4, 8 and 16 s and stops after 5 attempts", async () => {
    ack.mockRejectedValue(transient);
    acknowledgeOutcomeOnce("backend-1", "ep-1", "ep-1");
    await vi.advanceTimersByTimeAsync(0);
    expect(ack).toHaveBeenCalledTimes(1);

    for (const [delayMs, attempts] of [[2_000, 2], [4_000, 3], [8_000, 4], [16_000, 5]] as const) {
      await vi.advanceTimersByTimeAsync(delayMs - 1);
      expect(ack).toHaveBeenCalledTimes(attempts - 1);
      await vi.advanceTimersByTimeAsync(1);
      expect(ack).toHaveBeenCalledTimes(attempts);
    }

    await vi.advanceTimersByTimeAsync(10 * 60_000);
    expect(ack).toHaveBeenCalledTimes(5);
    expect(vi.getTimerCount()).toBe(0);
    expect(vi.mocked(noteAck).mock.calls.filter(([, result]) => result === "error")).toEqual(
      Array.from({ length: 5 }, () => ["backend-1", "error", "DAEMON_UNAVAILABLE"]),
    );

    acknowledgeOutcomeOnce("backend-1", "ep-1", "ep-1");
    await vi.advanceTimersByTimeAsync(0);
    expect(ack).toHaveBeenCalledTimes(6);
  });

  it("starts one new bounded round for a key whose transient retries ran out", async () => {
    ack.mockRejectedValue(transient);
    acknowledgeOutcomeOnce("backend-1", "done:1");
    await vi.runAllTimersAsync();
    expect(ack).toHaveBeenCalledTimes(5);

    ack.mockReset().mockResolvedValue(undefined);
    acknowledgeOutcomeOnce("backend-1", "done:1");
    acknowledgeOutcomeOnce("backend-1", "done:1");
    await vi.runAllTimersAsync();
    expect(ack).toHaveBeenCalledTimes(1);

    acknowledgeOutcomeOnce("backend-1", "done:1");
    await vi.runAllTimersAsync();
    expect(ack).toHaveBeenCalledTimes(1);
  });

  it("does not send twice when an old round that ran out of retries ends after its key came back", async () => {
    ack.mockImplementation((_id, episodeId) =>
      episodeId === "new" || episodeId === "filler" ? Promise.resolve() : Promise.reject(transient),
    );
    acknowledgeOutcomeOnce("backend-1", "done:1", "old");
    await vi.advanceTimersByTimeAsync(0);
    for (let i = 0; i < 8; i += 1) acknowledgeOutcomeOnce("backend-1", `filler-${i}`, "filler");
    acknowledgeOutcomeOnce("backend-1", "done:1", "new");
    await vi.runAllTimersAsync();
    expect(ack.mock.calls.filter(([, episodeId]) => episodeId === "old")).toHaveLength(5);
    expect(ack.mock.calls.filter(([, episodeId]) => episodeId === "new")).toHaveLength(1);

    acknowledgeOutcomeOnce("backend-1", "done:1", "new");
    await vi.runAllTimersAsync();
    expect(ack.mock.calls.filter(([, episodeId]) => episodeId === "new")).toHaveLength(1);
  });

  it("does not retry SESSION_NOT_FOUND", async () => {
    ack.mockRejectedValue({ code: "SESSION_NOT_FOUND", message: "gone", details: {} });
    acknowledgeOutcomeOnce("backend-1", "ep-1", "ep-1");
    await vi.advanceTimersByTimeAsync(60_000);
    expect(ack).toHaveBeenCalledTimes(1);
    expect(noteAck).toHaveBeenCalledWith("backend-1", "error", "SESSION_NOT_FOUND");
    expect(vi.getTimerCount()).toBe(0);

    acknowledgeOutcomeOnce("backend-1", "ep-1", "ep-1");
    await vi.runAllTimersAsync();
    expect(ack).toHaveBeenCalledTimes(1);
  });

  it("retries a bridge that throws synchronously", async () => {
    ack.mockImplementationOnce(() => {
      throw new Error("no native bridge");
    });
    acknowledgeOutcomeOnce("backend-1", "ep-1", "ep-1");
    await vi.advanceTimersByTimeAsync(2_000);
    expect(ack).toHaveBeenCalledTimes(2);
    expect(noteAck).toHaveBeenCalledWith("backend-1", "ok");
  });

  it("sends nothing for a null key", async () => {
    acknowledgeOutcomeOnce("backend-1", null, "ep-1");
    await vi.runAllTimersAsync();
    expect(ack).not.toHaveBeenCalled();
    expect(noteAck).not.toHaveBeenCalled();
  });

  it("forgets the oldest of more than 8 outcomes per session", async () => {
    for (let i = 0; i <= 8; i += 1) acknowledgeOutcomeOnce("backend-1", `ep-${i}`, `ep-${i}`);
    await vi.runAllTimersAsync();
    expect(ack).toHaveBeenCalledTimes(9);

    acknowledgeOutcomeOnce("backend-1", "ep-8", "ep-8");
    acknowledgeOutcomeOnce("backend-1", "ep-0", "ep-0");
    await vi.runAllTimersAsync();
    expect(ack).toHaveBeenCalledTimes(10);
    expect(ack).toHaveBeenLastCalledWith("backend-1", "ep-0");
  });

  it("keeps a recently skipped key over older ones", async () => {
    for (let i = 0; i < 8; i += 1) acknowledgeOutcomeOnce("backend-1", `ep-${i}`, `ep-${i}`);
    acknowledgeOutcomeOnce("backend-1", "ep-0", "ep-0");
    acknowledgeOutcomeOnce("backend-1", "ep-8", "ep-8");
    await vi.runAllTimersAsync();
    expect(ack).toHaveBeenCalledTimes(9);

    acknowledgeOutcomeOnce("backend-1", "ep-0", "ep-0");
    await vi.runAllTimersAsync();
    expect(ack).toHaveBeenCalledTimes(9);

    acknowledgeOutcomeOnce("backend-1", "ep-1", "ep-1");
    await vi.runAllTimersAsync();
    expect(ack).toHaveBeenCalledTimes(10);
    expect(ack).toHaveBeenLastCalledWith("backend-1", "ep-1");
  });
});
