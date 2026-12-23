import { act, renderHook, waitFor } from "@testing-library/react";
import { describe, expect, it } from "vitest";

import { SUPERVISOR_STANDBY } from "../../lib/supervisorChat";
import { chatRouteText } from "./PhoneChatPanel";
import { chatInputs, fakeMachine, json, THREAD } from "./phoneChatTestUtils";
import { createRoutedChatTransport, usePhoneChatTransport } from "./usePhoneChatTransport";

const TURNS = "POST /api/v1/supervisor/chat/threads/thr-123/turns";
const OUTBOX = "GET /api/v1/supervisor/chat/outbox";
const MEMORIES = "GET /api/v1/supervisor/memories";
const DETAIL = "GET /api/v1/supervisor/chat/threads/thr-123";

const completed = (body: unknown) =>
  json(200, { threadId: "thr-123", requestId: (body as { requestId: string }).requestId, status: "completed", replayed: false });
const queuedEntry = { requestId: "req-1", threadId: "thr-123", prompt: "ship it", originMachineId: "mach-standby", createdAt: "2026-12-16T00:00:00Z", state: "queued" };

describe("usePhoneChatTransport", () => {
  it("sends every op to the lease holder while it answers", async () => {
    const holder = fakeMachine("mach-holder", "Studio", { [TURNS]: completed, [DETAIL]: () => json(200, { thread: THREAD, turns: [], children: [] }) });
    const standby = fakeMachine("mach-standby", "Laptop", { [TURNS]: () => json(202, { status: "queued", requestId: "x", reason: "" }) });
    const inputs = chatInputs([holder, standby], "mach-holder");
    const { result } = renderHook(() => usePhoneChatTransport(inputs));

    let sent: Awaited<ReturnType<typeof result.current.client.sendTurn>> | undefined;
    await act(async () => {
      sent = await result.current.client.sendTurn("thr-123", { prompt: "hi", requestId: "req-a" });
    });
    expect(sent?.ok && sent.value.status).toBe("completed");
    expect(holder.requests).toContain(TURNS);
    expect(standby.requests).not.toContain(TURNS);
    expect(chatRouteText(result.current)).toBe("Running on Studio");
  });

  it("follows a 409 SUPERVISOR_STANDBY to the holder it names", async () => {
    const stale = fakeMachine("mach-old", "Old desk", {
      [TURNS]: () => json(409, { error: { code: SUPERVISOR_STANDBY, message: "standby", details: { holderMachineId: "mach-holder", holderLabel: "Studio" } } }),
    });
    const holder = fakeMachine("mach-holder", "Studio", { [TURNS]: completed });
    const transport = createRoutedChatTransport(chatInputs([stale, holder], "mach-old"));

    const sent = await transport.run({ op: "sendTurn", threadId: "thr-123", input: { prompt: "hi", requestId: "req-b" } });
    expect(sent.ok).toBe(true);
    expect(holder.requests).toEqual([TURNS]);
    expect(transport.route().holder).toEqual({ machineId: "mach-holder", label: "Studio" });
    expect(chatRouteText(transport.route())).toBe("Running on Studio");
  });

  it("queues a send on the first reachable standby when the holder is unreachable, with the same requestId", async () => {
    const holder = fakeMachine("mach-holder", "Studio", { [TURNS]: () => "throw" });
    const offline = fakeMachine("mach-gone", "Old desk", null);
    const bodies: unknown[] = [];
    const standby = fakeMachine("mach-standby", "Laptop", {
      [TURNS]: (body) => {
        bodies.push(body);
        return json(202, { status: "queued", requestId: "req-c", holderMachineId: "mach-holder", reason: "holder unreachable" });
      },
      [OUTBOX]: () => json(200, { machineId: "mach-standby", entries: [queuedEntry] }),
    });
    const inputs = chatInputs([holder, offline, standby], "mach-holder");
    const { result } = renderHook(() => usePhoneChatTransport(inputs));

    let sent: Awaited<ReturnType<typeof result.current.client.sendTurn>> | undefined;
    await act(async () => {
      sent = await result.current.client.sendTurn("thr-123", { prompt: "ship it", requestId: "req-c" });
    });
    expect(sent?.ok && sent.value.status).toBe("queued");
    expect(bodies).toEqual([{ prompt: "ship it", requestId: "req-c" }]);
    await waitFor(() => expect(result.current.queued).toBe(1));
    expect(result.current.holderReachable).toBe(false);
    expect(result.current.queueMachine).toEqual({ machineId: "mach-standby", label: "Laptop" });
    expect(chatRouteText(result.current)).toBe("Studio unreachable · 1 queued on Laptop");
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
    expect(chatRouteText(transport.route())).toBe("Studio unreachable");
  });

  it("never waits on a standby whose Ferryx has no outbox", async () => {
    const holder = fakeMachine("mach-holder", "Studio", { [OUTBOX]: () => "throw" });
    const older = fakeMachine("mach-older", "Old desk", {});
    const transport = createRoutedChatTransport(chatInputs([holder, older], "mach-holder"));

    const list = await transport.run({ op: "outboxList" });
    expect(list).toMatchObject({ ok: false, error: { message: "Could not reach the supervisor." } });
    expect(older.requests).toEqual([OUTBOX]);
    expect(transport.route().queueMachine).toBeNull();
  });
});
