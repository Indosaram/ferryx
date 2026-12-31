import { act, renderHook, waitFor } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";

import { SUPERVISOR_STANDBY } from "../../lib/supervisorChat";
import { RECONNECT_RETRY_MS } from "../../lib/supervisorConnection";
import { chatInputs, fakeMachine, json, THREAD } from "./phoneChatTestUtils";
import { createRoutedChatTransport, usePhoneChatTransport } from "./usePhoneChatTransport";

const MEMORIES = "GET /api/v1/supervisor/memories";
const DETAIL = "GET /api/v1/supervisor/chat/threads/thr-123";
const detail = () => json(200, { thread: THREAD, turns: [], children: [] });

describe("usePhoneChatTransport", () => {
  it("sends every op to the lease holder while it answers", async () => {
    const holder = fakeMachine("mach-holder", "Studio", { [DETAIL]: detail });
    const standby = fakeMachine("mach-standby", "Laptop", { [DETAIL]: detail });
    const inputs = chatInputs([holder, standby], "mach-holder");
    const { result } = renderHook(() => usePhoneChatTransport(inputs));

    const read = await result.current.client.threadDetail("thr-123");
    expect(read.ok).toBe(true);
    expect(holder.requests).toContain(DETAIL);
    expect(standby.requests).not.toContain(DETAIL);
    await waitFor(() => expect(result.current).toMatchObject({ holder: { label: "Studio" }, holderReachable: true }));
  });

  it("follows a 409 SUPERVISOR_STANDBY to the holder it names", async () => {
    const stale = fakeMachine("mach-old", "Old desk", {
      [DETAIL]: () => json(409, { error: { code: SUPERVISOR_STANDBY, message: "standby", details: { holderMachineId: "mach-holder", holderLabel: "Studio" } } }),
    });
    const holder = fakeMachine("mach-holder", "Studio", { [DETAIL]: detail });
    const transport = createRoutedChatTransport(chatInputs([stale, holder], "mach-old"));

    const read = await transport.run({ op: "threadDetail", threadId: "thr-123" });
    expect(read.ok).toBe(true);
    expect(holder.requests).toEqual([DETAIL]);
    expect(transport.route().holder).toEqual({ machineId: "mach-holder", label: "Studio" });
    expect(transport.route().holderReachable).toBe(true);
  });

  it("asks an unreachable holder again on its own until it answers", async () => {
    vi.useFakeTimers();
    try {
      let up = false;
      const holder = fakeMachine("mach-holder", "Studio", {
        [DETAIL]: () => (up ? detail() : "throw"),
        "GET /api/v1/supervisor/chat/harnesses": () => (up ? json(200, { harnesses: [] }) : "throw"),
      });
      const inputs = chatInputs([holder], "mach-holder");
      const { result } = renderHook(() => usePhoneChatTransport(inputs));
      await act(async () => void (await result.current.client.threadDetail("thr-123")));
      expect(result.current.holderReachable).toBe(false);
      up = true;
      await act(async () => vi.advanceTimersByTimeAsync(RECONNECT_RETRY_MS));
      expect(result.current.holderReachable).toBe(true);
    } finally {
      vi.useRealTimers();
    }
  });

  it("reads and writes memory on a standby while the holder has no tunnel", async () => {
    const holder = fakeMachine("mach-holder", "Studio", null);
    const memory = { memoryId: "mem-1", scope: "all_projects", content: "Use bun", deleted: false };
    const standby = fakeMachine("mach-standby", "Laptop", {
      [MEMORIES]: () => json(200, { memories: [memory] }),
      "POST /api/v1/supervisor/memories": (body) => json(200, { memory: { ...memory, ...(body as object), memoryId: "mem-2" } }),
    });
    const transport = createRoutedChatTransport(chatInputs([holder, standby], "mach-holder"));

    const read = await transport.run({ op: "queryMemories", query: { q: "bun" } });
    expect(read.ok && read.value.memories.map((m) => m.memoryId)).toEqual(["mem-1"]);
    const put = await transport.run({ op: "putMemory", input: { scope: "all_projects", content: "Prefer small PRs" } });
    expect(put.ok && put.value.memory.memoryId).toBe("mem-2");
    expect(standby.requests).toEqual([MEMORIES, "POST /api/v1/supervisor/memories"]);
  });

  // The memory view names the computer whose problems it shows: a standby's are not the holder's.
  it("says which computer answered a memory read", async () => {
    const answers = { [MEMORIES]: () => json(200, { memories: [] }) };
    const holder = fakeMachine("mach-holder", "Studio", null);
    const standby = fakeMachine("mach-standby", "Laptop", answers);
    const fromStandby = await createRoutedChatTransport(chatInputs([holder, standby], "mach-holder")).run({ op: "queryMemories", query: {} });
    expect(fromStandby.ok && fromStandby.value.answeredOn).toBe("Laptop");
    const fromHolder = await createRoutedChatTransport(chatInputs([fakeMachine("mach-holder", "Studio", answers), standby], "mach-holder")).run({ op: "queryMemories", query: {} });
    expect(fromHolder.ok && fromHolder.value.answeredOn).toBe("Studio");
  });

  it("keeps thread reads on the holder: a standby is never asked for them", async () => {
    const holder = fakeMachine("mach-holder", "Studio", { [DETAIL]: () => "throw" });
    const standby = fakeMachine("mach-standby", "Laptop", { [DETAIL]: () => json(200, { thread: THREAD, turns: [], children: [] }) });
    const transport = createRoutedChatTransport(chatInputs([holder, standby], "mach-holder"));

    const detail = await transport.run({ op: "threadDetail", threadId: "thr-123" });
    expect(detail.ok).toBe(false);
    expect(standby.requests).toEqual([]);
    expect(transport.route().holderReachable).toBe(false);
  });

  it("skips a standby whose Ferryx has no memory route", async () => {
    const holder = fakeMachine("mach-holder", "Studio", null);
    const older = fakeMachine("mach-older", "Old desk", {});
    const standby = fakeMachine("mach-standby", "Laptop", { [MEMORIES]: () => json(200, { memories: [] }) });
    const transport = createRoutedChatTransport(chatInputs([holder, older, standby], "mach-holder"));

    const read = await transport.run({ op: "queryMemories", query: {} });
    expect(read.ok && read.value.answeredOn).toBe("Laptop");
    expect(older.requests).toEqual([MEMORIES]);
  });
});
