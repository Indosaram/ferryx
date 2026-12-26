import { act, renderHook } from "@testing-library/react";
import { afterEach, describe, expect, it } from "vitest";

import type { ChatEvent } from "./supervisorChatTypes";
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

  it.each([
    { kind: "turnAssistant", threadId: "t1", turnId: "a1", requestId: "r1", content: "hi", createdAt: "2026-12-25T00:00:00Z" },
    { kind: "turnCancelled", threadId: "t1", turnId: "u1", assistantTurnId: "a1", requestId: "r1", createdAt: "2026-12-25T00:00:00Z" },
    { kind: "turnError", threadId: "t1", turnId: "u1", requestId: "r1", error: "boom", createdAt: "2026-12-25T00:00:00Z" },
  ] satisfies readonly ChatEvent[])("ignores frames of a turn after its $kind", (terminal) => {
    const frame = (turnId: string, requestId: string): ChatEvent => ({
      kind: "turnDelta", threadId: "t1", turnId, requestId, delta: "x", seq: 0,
    });
    observeSupervisorChatEvent("bot-a", frame("a1", "r1"));
    observeSupervisorChatEvent("bot-a", terminal);
    const settled = getSupervisorMood("bot-a");
    observeSupervisorChatEvent("bot-a", frame("a1", "r1"));
    observeSupervisorChatEvent("bot-a", { kind: "activityChanged", threadId: "t1", turnId: "a1", state: "thinking" });
    expect(getSupervisorMood("bot-a")).toBe(settled);

    observeSupervisorChatEvent("bot-a", frame("a2", "r2"));
    expect(getSupervisorMood("bot-a")).toBe("thinking");
  });

  it("stays busy when a question is shown again beside a running turn", () => {
    observeSupervisorChatEvent("bot-a", { kind: "activityChanged", threadId: "t1", turnId: "a1", state: "thinking" });
    observeSupervisorChatEvent("bot-a", {
      kind: "turnAssistant", threadId: "t1", turnId: "p1", requestId: "p1", content: "Which project?",
      createdAt: "2026-12-25T00:00:00Z",
    });
    expect(getSupervisorMood("bot-a")).toBe("thinking");
  });
});
