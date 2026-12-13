import { beforeEach, describe, expect, it, vi } from "vitest";

const invoke = vi.fn();
vi.mock("@tauri-apps/api/core", () => ({ invoke: (...args: unknown[]) => invoke(...args), isTauri: () => true }));

import { listPredecessors, retirePredecessor } from "./daemonPredecessors";

const predecessor = {
  pid: 4242,
  start: 1_765_000_000_123_456,
  version: "2026.1207.1",
  sessionIds: ["s1", "s2"],
  rssBytes: 52_428_800,
};

describe("daemon predecessor commands", () => {
  beforeEach(() => invoke.mockReset());

  it("lists predecessors through the typed command", async () => {
    invoke.mockResolvedValueOnce([predecessor]);
    expect(await listPredecessors()).toEqual({ status: "ok", predecessors: [predecessor] });
    expect(invoke).toHaveBeenCalledWith("cmd_daemon_predecessors");
  });

  it("UNSUPPORTED is a typed result for both commands, keyed on the code alone", async () => {
    const unsupported = { code: "UNSUPPORTED", message: "Retire is fine here", details: {} };
    invoke.mockRejectedValueOnce(unsupported);
    expect(await listPredecessors()).toEqual({ status: "unsupported" });
    invoke.mockRejectedValueOnce(unsupported);
    expect(await retirePredecessor(1, 2, [])).toEqual({ status: "unsupported" });
  });

  it("an unrelated list failure is surfaced, not hidden as unsupported", async () => {
    invoke.mockRejectedValueOnce({ code: "DAEMON_UNAVAILABLE", message: "UNSUPPORTED", details: {} });
    expect(await listPredecessors()).toEqual({
      status: "error",
      error: { code: "DAEMON_UNAVAILABLE", message: "UNSUPPORTED", details: {} },
    });
  });

  it("retire sends the exact pid, start and confirmed sessions once", async () => {
    const results = [
      { sessionId: "s1", outcome: "drained", code: null },
      { sessionId: "s2", outcome: "restored", code: null },
    ];
    invoke.mockResolvedValueOnce(results);
    expect(await retirePredecessor(predecessor.pid, predecessor.start, predecessor.sessionIds)).toEqual({
      status: "ok",
      results,
    });
    expect(invoke).toHaveBeenCalledTimes(1);
    expect(invoke).toHaveBeenCalledWith("cmd_daemon_retire_predecessor", {
      pid: 4242,
      start: 1_765_000_000_123_456,
      confirmSessions: ["s1", "s2"],
    });
  });

  it("SESSIONS_CHANGED carries the current ids; malformed ids are unknown", async () => {
    invoke.mockRejectedValueOnce({
      code: "SESSIONS_CHANGED",
      message: "changed",
      details: { pid: 4242, sessionIds: ["s1", "s3"] },
    });
    expect(await retirePredecessor(4242, 1, ["s1", "s2"])).toEqual({
      status: "sessionsChanged",
      sessionIds: ["s1", "s3"],
    });
    invoke.mockRejectedValueOnce({ code: "SESSIONS_CHANGED", message: "changed", details: { sessionIds: [7] } });
    expect(await retirePredecessor(4242, 1, ["s1"])).toEqual({ status: "sessionsChanged", sessionIds: null });
  });

  it("a retire whose reply was lost (IO_ERROR ambiguousDelivery) is an unknown outcome", async () => {
    invoke.mockRejectedValueOnce({
      code: "IO_ERROR",
      message: "Daemon request 'RetirePredecessor' may have been delivered before the connection failed; refusing automatic retry",
      details: {
        type: "ambiguousDelivery",
        requestType: "RetirePredecessor",
        causeCode: "TIMEOUT",
        causeMessage: "Daemon request timed out",
        retryJoinsSend: false,
      },
    });
    expect(await retirePredecessor(4242, 1, ["s1"])).toEqual({ status: "unknown" });
    const plainIo = { code: "IO_ERROR", message: "ambiguousDelivery", details: { type: "other" } };
    invoke.mockRejectedValueOnce(plainIo);
    expect(await retirePredecessor(4242, 1, ["s1"])).toEqual({ status: "refused", error: plainIo });
  });

  it("every other refusal keeps its code and details", async () => {
    const error = {
      code: "PREDECESSOR_SESSION_SHARED",
      message: "shared",
      details: { pid: 4242, sessionIds: ["s1"], routedBy: [{ pid: 7 }] },
    };
    invoke.mockRejectedValueOnce(error);
    expect(await retirePredecessor(4242, 1, ["s1"])).toEqual({ status: "refused", error });
  });
});
