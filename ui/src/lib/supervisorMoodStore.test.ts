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

const AT = "2026-12-25T00:00:00Z";
const asked: ChatEvent = { kind: "turnUser", threadId: "t1", turnId: "u1", requestId: "r1", content: "status?", createdAt: AT };

describe("supervisorMoodStore", () => {
  it("tracks per-supervisor mood across stored turns and decisions", () => {
    const { result } = renderHook(() => useSupervisorMood("bot-a"));
    expect(result.current).toBe("idle");

    act(() => observeSupervisorChatEvent("bot-a", asked));
    expect(result.current).toBe("thinking");
    expect(getSupervisorMood("bot-b")).toBe("idle");

    act(() => setSupervisorDecisions("bot-a", 0, 1));
    expect(result.current).toBe("working");

    // Pending decisions take highest precedence (`blocked`).
    act(() => setSupervisorDecisions("bot-a", 1));
    expect(result.current).toBe("blocked");

    act(() => {
      setSupervisorDecisions("bot-a", 0, 0);
      observeSupervisorChatEvent("bot-a", { kind: "turnAssistant", threadId: "t1", turnId: "a1", requestId: "r1", content: "All done", createdAt: AT });
    });
    expect(result.current).toBe("done");
  });

  it("goes back to idle when a turn fails", () => {
    observeSupervisorChatEvent("bot-a", asked);
    expect(getSupervisorMood("bot-a")).toBe("thinking");
    observeSupervisorChatEvent("bot-a", { kind: "turnError", threadId: "t1", turnId: "u1", requestId: "r1", error: "boom", createdAt: AT });
    expect(getSupervisorMood("bot-a")).toBe("idle");
  });

  it("stays busy when a question is shown again beside a pending reply", () => {
    observeSupervisorChatEvent("bot-a", asked);
    observeSupervisorChatEvent("bot-a", {
      kind: "turnAssistant", threadId: "t1", turnId: "p1", requestId: "p1", content: "Which project?", createdAt: AT,
    });
    expect(getSupervisorMood("bot-a")).toBe("thinking");
  });

  it("ignores a memory change", () => {
    observeSupervisorChatEvent("bot-a", asked);
    observeSupervisorChatEvent("bot-a", { kind: "memoryChanged", applied: 2 });
    expect(getSupervisorMood("bot-a")).toBe("thinking");
  });
});
