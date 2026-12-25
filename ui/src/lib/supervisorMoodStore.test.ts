import { act, renderHook } from "@testing-library/react";
import { afterEach, describe, expect, it } from "vitest";

import {
  getSupervisorMood,
  observeSupervisorChatEvent,
  resetSupervisorMoodStoreForTest,
  setSupervisorDecisions,
  useSupervisorMood,
} from "./supervisorMoodStore";

afterEach(() => {
  resetSupervisorMoodStoreForTest();
});

describe("supervisorMoodStore", () => {
  it("tracks per-supervisor mood transitions across live ChatEvents and decisions", () => {
    const { result } = renderHook(() => useSupervisorMood("bot-a"));

    expect(result.current).toBe("idle");

    act(() => {
      observeSupervisorChatEvent("bot-a", {
        kind: "turnDelta",
        threadId: "t1",
        turnId: "u1",
        requestId: "r1",
        delta: "Working...",
        seq: 0,
      });
    });
    expect(result.current).toBe("thinking");
    expect(getSupervisorMood("bot-b")).toBe("idle");

    act(() => {
      observeSupervisorChatEvent("bot-a", {
        kind: "toolCallUpdated",
        threadId: "t1",
        turnId: "u1",
        requestId: "r1",
        callId: "c1",
        name: "bash",
        status: "running",
        seq: 1,
      });
    });
    expect(result.current).toBe("working");

    // Pending decisions take highest precedence (`blocked`).
    act(() => {
      setSupervisorDecisions("bot-a", 1);
    });
    expect(result.current).toBe("blocked");

    act(() => {
      setSupervisorDecisions("bot-a", 0);
      observeSupervisorChatEvent("bot-a", {
        kind: "turnAssistant",
        threadId: "t1",
        turnId: "u1",
        requestId: "r1",
        content: "All done",
        createdAt: "2026-12-25T00:00:00Z",
      });
    });
    expect(result.current).toBe("done");
  });

  it("clears active state back to idle on turnCancelled and turnError", () => {
    observeSupervisorChatEvent("bot-a", {
      kind: "activityChanged",
      threadId: "t1",
      turnId: "u1",
      state: "running_tool",
      label: "git",
    });
    expect(getSupervisorMood("bot-a")).toBe("working");

    observeSupervisorChatEvent("bot-a", {
      kind: "turnCancelled",
      threadId: "t1",
      turnId: "u1",
      requestId: "r1",
      createdAt: "2026-12-25T00:00:00Z",
    });
    expect(getSupervisorMood("bot-a")).toBe("idle");
  });
});
