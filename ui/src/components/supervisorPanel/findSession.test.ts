import { afterEach, describe, expect, it, vi } from "vitest";

const invoke = vi.hoisted(() => vi.fn());
vi.mock("@tauri-apps/api/core", () => ({ invoke }));

import type { WorkspaceState } from "../../state/workspaceStore";
import { resetPairedSessionOwnersForTest, resolvePairedSessionOwners, subscribePairedSessionOwners } from "../../lib/pairedSessionOwners";
import { findSessionByBackendId, localBackendSessionId } from "./findSession";

const state = (sessions: Record<string, { id: string; backendSessionId: string | null; lastBackendSessionId?: string }>) =>
  ({ sessions }) as unknown as WorkspaceState;

afterEach(() => resetPairedSessionOwnersForTest());

describe("findSessionByBackendId", () => {
  it("finds a paired pane by its owner's session id once the daemon names it", async () => {
    invoke.mockResolvedValue("owner-1");
    const states: Array<[string, WorkspaceState]> = [
      ["w1", state({ a: { id: "a", backendSessionId: "daemon-session:abc" } })],
    ];
    expect(findSessionByBackendId("mac:owner-1", states)).toBeNull();

    const resolved = new Promise<void>((resolve) => {
      const unsubscribe = subscribePairedSessionOwners(() => { unsubscribe(); resolve(); });
    });
    resolvePairedSessionOwners(["daemon-session:abc"]);
    await resolved;

    expect(invoke).toHaveBeenCalledWith("cmd_paired_session_owner", { sessionId: "daemon-session:abc" });
    expect(findSessionByBackendId("mac:owner-1", states)).toEqual({ workspaceId: "w1", sessionId: "a" });
  });

  it("asks again after a failed owner lookup", async () => {
    vi.useFakeTimers();
    vi.spyOn(console, "warn").mockImplementation(() => undefined);
    try {
      invoke.mockReset().mockRejectedValueOnce(new Error("daemon busy")).mockResolvedValue("owner-2");
      resolvePairedSessionOwners(["daemon-session:def"]);
      await vi.runAllTimersAsync();
      expect(invoke).toHaveBeenCalledTimes(2);
      expect(findSessionByBackendId("mac:owner-2", [
        ["w1", state({ a: { id: "a", backendSessionId: "daemon-session:def" } })],
      ])).toEqual({ workspaceId: "w1", sessionId: "a" });
    } finally {
      vi.useRealTimers();
      vi.restoreAllMocks();
    }
  });

  it("matches the backend id after the host prefix across workspaces", () => {
    const found = findSessionByBackendId("mac:b-2", [
      ["w1", state({ a: { id: "a", backendSessionId: "b-1" } })],
      ["w2", state({ c: { id: "c", backendSessionId: "b-2" } })],
    ]);
    expect(found).toEqual({ workspaceId: "w2", sessionId: "c" });
  });

  it("finds the pane a session ended in, after any pane that runs it", () => {
    const ended = { id: "a", backendSessionId: null, lastBackendSessionId: "b-1" };
    expect(findSessionByBackendId("local:b-1", [["w1", state({ a: ended })]])).toEqual({ workspaceId: "w1", sessionId: "a" });
    expect(findSessionByBackendId("local:b-1", [
      ["w1", state({ a: ended })],
      ["w2", state({ c: { id: "c", backendSessionId: "b-1" } })],
    ])).toEqual({ workspaceId: "w2", sessionId: "c" });
  });

  it("returns null when no open pane runs the session", () => {
    expect(findSessionByBackendId("mac:b-9", [["w1", state({})]])).toBeNull();
  });
});

describe("localBackendSessionId", () => {
  it("names the daemon session of a local ref only", () => {
    expect(localBackendSessionId("local:b-1")).toBe("b-1");
    expect(localBackendSessionId("local:")).toBeNull();
    expect(localBackendSessionId("mac:b-1")).toBeNull();
    expect(localBackendSessionId("relay:http://127.0.0.1:8787#machine-1:b-1")).toBeNull();
  });
});
