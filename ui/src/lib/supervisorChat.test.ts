import { afterEach, describe, expect, it, vi } from "vitest";

import { createSupervisorFrameBus } from "../remote/home/machineSupervisorSources";
import type { SupervisorFetch } from "../remote/remoteSupervisor";
import {
  CHAT_OFFLINE,
  CHAT_OP_UNAVAILABLE,
  chatEventTouchesThread,
  createSupervisorChatClient,
  desktopChatTransport,
  encodeTurnAttachment,
  newRequestId,
  parseChatEvent,
  phoneChatRoute,
  phoneChatTransport,
  SUPERVISOR_CHAT_COMMAND,
  SUPERVISOR_CHAT_EVENT,
  SUPERVISOR_STANDBY,
  type ChatEvent,
  type ChatOp,
} from "./supervisorChat";
import { createFakeChatTransport } from "./supervisorChatFake";

const turnUser: ChatEvent = { kind: "turnUser", threadId: "t1", turnId: "u1", createdAt: "2026-12-16T00:00:00Z" };

function fakeListen() {
  const handlers = new Map<string, (event: { payload: unknown }) => void>();
  const unlisten = vi.fn();
  const listen = vi.fn(async (event: string, handler: (event: { payload: unknown }) => void) => {
    handlers.set(event, handler);
    return unlisten;
  });
  return { listen, unlisten, fire: (event: string, payload: unknown) => handlers.get(event)?.({ payload }) };
}

describe("desktop transport", () => {
  it("invokes cmd_supervisor_chat with the op and returns its answer", async () => {
    const invoke = vi.fn(async () => ({ threads: [] }));
    const client = createSupervisorChatClient(desktopChatTransport({ invoke, listen: fakeListen().listen }));
    const result = await client.listThreads({ topLevelOnly: true });
    expect(result).toEqual({ ok: true, value: { threads: [] } });
    expect(invoke).toHaveBeenCalledWith(SUPERVISOR_CHAT_COMMAND, { op: { op: "listThreads", query: { topLevelOnly: true } } });
  });

  it("keeps the hub code from a structured IPC error and the holder it names", async () => {
    const invoke = vi.fn(async () => {
      throw { code: "CONFLICT", message: "standby", details: { code: SUPERVISOR_STANDBY, message: "held elsewhere", holderMachineId: "m2", holderLabel: "Studio" } };
    });
    const transport = desktopChatTransport({ invoke, listen: fakeListen().listen });
    const result = await transport.run({ op: "threadDetail", threadId: "t1" });
    expect(result).toEqual({
      ok: false,
      error: { code: SUPERVISOR_STANDBY, message: "held elsewhere", status: null, holderMachineId: "m2", holderLabel: "Studio" },
    });
  });

  it("falls back to OFFLINE for an unstructured failure", async () => {
    const transport = desktopChatTransport({ invoke: async () => Promise.reject(new Error("socket closed")), listen: fakeListen().listen });
    const result = await transport.run({ op: "listHarnesses" });
    expect(result.ok ? null : result.error.code).toBe(CHAT_OFFLINE);
    // A thrown JS error is not the daemon's message: its raw text never reaches the user.
    expect(result.ok ? "" : result.error.message).not.toContain("socket closed");
  });

  it("keeps a plain string rejection from the bridge as the message", async () => {
    const transport = desktopChatTransport({ invoke: async () => Promise.reject("daemon socket closed"), listen: fakeListen().listen });
    const result = await transport.run({ op: "listHarnesses" });
    expect(result).toMatchObject({ ok: false, error: { code: CHAT_OFFLINE, message: "daemon socket closed" } });
  });

  it("listens once, filters events per thread, and unlistens with the last subscriber", async () => {
    const events = fakeListen();
    const transport = desktopChatTransport({ invoke: vi.fn(), listen: events.listen });
    const all = vi.fn();
    const watched = vi.fn();
    const stopAll = transport.subscribe(all);
    const stopWatch = transport.watchThread("t1", watched);
    await events.listen.mock.results[0]?.value;
    expect(events.listen).toHaveBeenCalledTimes(1);
    expect(events.listen).toHaveBeenCalledWith(SUPERVISOR_CHAT_EVENT, expect.any(Function));

    events.fire(SUPERVISOR_CHAT_EVENT, turnUser);
    events.fire(SUPERVISOR_CHAT_EVENT, { ...turnUser, threadId: "other" });
    events.fire(SUPERVISOR_CHAT_EVENT, { kind: "memoryChanged", applied: 2 });
    events.fire(SUPERVISOR_CHAT_EVENT, { kind: "bogus" });
    expect(all).toHaveBeenCalledTimes(3);
    expect(watched).toHaveBeenCalledTimes(1);

    stopAll();
    expect(events.unlisten).not.toHaveBeenCalled();
    stopWatch();
    expect(events.unlisten).toHaveBeenCalledTimes(1);
  });
});

function fetchReturning(status: number, body: unknown) {
  return vi.fn<SupervisorFetch>(async () => ({ status, body: JSON.stringify(body) }));
}

describe("phone transport", () => {
  afterEach(() => {
    vi.useRealTimers();
  });

  it("maps ops onto the device routes", () => {
    const cases: [ChatOp, string, string][] = [
      [{ op: "listThreads", query: { projectBinding: "p 1", limit: 5 } }, "GET", "/api/v1/supervisor/chat/threads?projectBinding=p+1&limit=5"],
      [{ op: "createChildThread", parentThreadId: "a/b", input: {} }, "POST", "/api/v1/supervisor/chat/threads/a%2Fb/children"],
      [{ op: "threadEvents", threadId: "t1", sinceRevision: 3 }, "GET", "/api/v1/supervisor/chat/threads/t1/events?sinceRevision=3"],
      [{ op: "discoverHarnesses" }, "GET", "/api/v1/supervisor/harnesses/discover"],
      [{ op: "forgetMemory", memoryId: "m1" }, "DELETE", "/api/v1/supervisor/memories/m1"],
    ];
    for (const [op, method, path] of cases) expect(phoneChatRoute(op)).toMatchObject({ method, path });
    expect(phoneChatRoute({ op: "deleteHarness", harnessId: "h" })).toBeNull();
  });

  it("posts JSON and decodes a byte body", async () => {
    const fetch = vi.fn<SupervisorFetch>(async () => ({ status: 200, body: new TextEncoder().encode('{"threadId":"t1"}') }));
    const transport = phoneChatTransport({ fetch, machineId: "m1", bus: createSupervisorFrameBus() });
    const result = await transport.run({ op: "createThread", input: { title: "Plan" } });
    expect(fetch).toHaveBeenCalledWith("/api/v1/supervisor/chat/threads", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ title: "Plan" }),
    });
    expect(result.ok && result.value.threadId).toBe("t1");
  });

  it("parses the error envelope by code and keeps the HTTP status", async () => {
    const transport = phoneChatTransport({
      fetch: fetchReturning(409, { error: { code: SUPERVISOR_STANDBY, message: "standby", details: { holderMachineId: "m9" } } }),
      machineId: "m1",
      bus: createSupervisorFrameBus(),
    });
    const result = await transport.run({ op: "threadDetail", threadId: "t1" });
    expect(result).toEqual({ ok: false, error: { code: SUPERVISOR_STANDBY, message: "standby", status: 409, holderMachineId: "m9", holderLabel: null } });
  });

  it("names an unparsable refusal by status and refuses unrouted ops without fetching", async () => {
    const fetch = vi.fn<SupervisorFetch>(async () => ({ status: 502, body: "<html>" }));
    const transport = phoneChatTransport({ fetch, machineId: "m1", bus: createSupervisorFrameBus() });
    const bad = await transport.run({ op: "listHarnesses" });
    expect(bad.ok ? null : bad.error.code).toBe("HTTP_502");
    fetch.mockClear();
    const unrouted = await transport.run({ op: "upsertHarness", input: { name: "x", kind: "custom", command: "x" } });
    expect(unrouted.ok ? null : unrouted.error.code).toBe(CHAT_OP_UNAVAILABLE);
    expect(fetch).not.toHaveBeenCalled();
  });

  it("hears supervisorChat frames for its machine only", () => {
    const bus = createSupervisorFrameBus();
    const transport = phoneChatTransport({ fetch: fetchReturning(200, { events: [] }), machineId: "m1", bus });
    const handler = vi.fn();
    const stop = transport.subscribe(handler);
    bus.emit("m1", { type: "supervisorChat", payload: turnUser });
    bus.emit("m2", { type: "supervisorChat", payload: turnUser });
    bus.emit("m1", { type: "supervisorStatus", payload: turnUser });
    expect(handler).toHaveBeenCalledTimes(1);
    expect(handler).toHaveBeenCalledWith(turnUser);
    stop();
    bus.emit("m1", { type: "supervisorChat", payload: turnUser });
    expect(handler).toHaveBeenCalledTimes(1);
  });

  it("polls threadEvents until the first chat frame, reporting only changes", async () => {
    vi.useFakeTimers();
    const bus = createSupervisorFrameBus();
    let events: { revision: number }[] = [];
    const fetch = vi.fn<SupervisorFetch>(async () => ({ status: 200, body: JSON.stringify({ events }) }));
    const transport = phoneChatTransport({ fetch, machineId: "m1", bus, pollIntervalMs: 1000 });
    const onChange = vi.fn();
    const stop = transport.watchThread("t1", onChange);

    await vi.advanceTimersByTimeAsync(0);
    expect(fetch).toHaveBeenCalledTimes(1);
    expect(fetch).toHaveBeenLastCalledWith("/api/v1/supervisor/chat/threads/t1/events", expect.objectContaining({ method: "GET" }));
    await vi.advanceTimersByTimeAsync(1000);
    expect(onChange).not.toHaveBeenCalled();

    events = [{ revision: 4 }];
    await vi.advanceTimersByTimeAsync(1000);
    expect(onChange).toHaveBeenCalledTimes(1);

    bus.emit("m1", { type: "supervisorChat", payload: turnUser });
    expect(onChange).toHaveBeenCalledTimes(2);
    const reads = fetch.mock.calls.length;
    await vi.advanceTimersByTimeAsync(5000);
    expect(fetch.mock.calls.length).toBe(reads);
    stop();
  });

  it("reports a thrown fetch as OFFLINE", async () => {
    const transport = phoneChatTransport({ fetch: async () => Promise.reject(new Error("relay down")), machineId: "m1", bus: createSupervisorFrameBus() });
    const result = await transport.run({ op: "listHarnesses" });
    expect(result).toMatchObject({ ok: false, error: { code: CHAT_OFFLINE, message: "Could not reach the supervisor." } });
  });
});

describe("fake transport", () => {
  it("creates a thread, reads it back and tells its watchers of its turns", async () => {
    const fake = createFakeChatTransport();
    const client = createSupervisorChatClient(fake);
    const created = await fake.run({ op: "createThread", input: { title: "Plan" } });
    if (!created.ok) throw new Error(created.error.message);
    const seen = vi.fn();
    client.watchThread(created.value.threadId, seen);
    fake.emit({ kind: "turnUser", threadId: created.value.threadId, turnId: "u1", requestId: newRequestId(), createdAt: "2026-12-16T00:00:00Z" });
    fake.emit({ kind: "turnUser", threadId: "another", turnId: "u2", createdAt: "2026-12-16T00:00:00Z" });
    expect(seen).toHaveBeenCalledTimes(1);
    const detail = await client.threadDetail(created.value.threadId);
    expect(detail.ok && detail.value.thread.title).toBe("Plan");
  });

  it("fails the next call once with the given code", async () => {
    const fake = createFakeChatTransport();
    fake.failNext("queryMemories", { code: SUPERVISOR_STANDBY, holderMachineId: "m2" });
    const first = await fake.run({ op: "queryMemories" });
    const second = await fake.run({ op: "queryMemories" });
    expect(first).toMatchObject({ ok: false, error: { code: SUPERVISOR_STANDBY, holderMachineId: "m2" } });
    expect(second.ok).toBe(true);
    expect(fake.calls.map((call) => call.op)).toEqual(["queryMemories", "queryMemories"]);
  });
});

describe("turn attachments", () => {
  it("encodes an image file as name, type and bare base64", async () => {
    const file = new File(["PNG"], "shot.png", { type: "image/png" });
    await expect(encodeTurnAttachment(file)).resolves.toEqual({ name: "shot.png", mime: "image/png", data: btoa("PNG") });
  });

  it("never passes a bare code on as the sentence to show", async () => {
    const missing = { status: 404, body: JSON.stringify({ error: { code: "NOT_FOUND", message: "NOT_FOUND" } }) };
    const transport = phoneChatTransport({ fetch: async () => missing, machineId: "m1", bus: createSupervisorFrameBus() });
    const result = await transport.run({ op: "listHarnesses" });
    expect(result).toMatchObject({
      ok: false,
      error: { code: "NOT_FOUND", status: 404, message: "The supervisor couldn't answer that. Try again." },
    });
  });
});

describe("MCP, retired chat events and ErrorAction contracts", () => {
  it("extracts userMessage and structured ErrorAction from desktop IPC and phone HTTP errors", async () => {
    const action = { kind: "openSettings", section: "harnesses", label: "Open settings" } as const;
    const invoke = vi.fn(async () => {
      throw {
        code: "CONFLICT",
        message: "raw message",
        details: {
          code: "HARNESS_IN_USE",
          message: "harness busy",
          userMessage: "Wait for the active turn to finish.",
          action,
        },
      };
    });
    const desktop = desktopChatTransport({ invoke, listen: fakeListen().listen });
    const desktopRes = await desktop.run({ op: "deleteHarness", harnessId: "h1" });
    expect(desktopRes).toEqual({
      ok: false,
      error: {
        code: "HARNESS_IN_USE",
        message: "harness busy",
        status: null,
        holderMachineId: null,
        holderLabel: null,
        userMessage: "Wait for the active turn to finish.",
        action,
      },
    });

    const linkAction = { kind: "link", url: "https://ferryx.dev/docs", label: "Read docs" } as const;
    const phone = phoneChatTransport({
      fetch: fetchReturning(403, {
        error: {
          code: "FORBIDDEN",
          message: "forbidden",
          details: { userMessage: "Sign in again to continue.", action: linkAction },
        },
      }),
      machineId: "m1",
      bus: createSupervisorFrameBus(),
    });
    const phoneRes = await phone.run({ op: "listMcpServers" });
    expect(phoneRes).toEqual({
      ok: false,
      error: {
        code: "FORBIDDEN",
        message: "forbidden",
        status: 403,
        holderMachineId: null,
        holderLabel: null,
        userMessage: "Sign in again to continue.",
        action: linkAction,
      },
    });
  });

  it("maps listMcpServers onto a camelCase phone route and forbids phone MCP writes", () => {
    expect(phoneChatRoute({ op: "listMcpServers", supervisorId: "bot-a" })).toEqual({
      method: "GET",
      path: "/api/v1/supervisor/mcp-servers?supervisorId=bot-a",
    });
    expect(
      phoneChatRoute({
        op: "upsertMcpServer",
        input: { name: "x", url: "https://mcp.example", authScheme: "no_auth" },
      }),
    ).toBeNull();
    expect(phoneChatRoute({ op: "deleteMcpServer", id: "mcp-1" })).toBeNull();
  });

  it("reads only stored turns and memory changes as chat events", () => {
    for (const kind of ["turnDelta", "activityChanged", "turnCancelled", "toolCallUpdated", "outboxChanged"]) {
      expect(parseChatEvent({ kind, threadId: "t1", turnId: "u1" })).toBeNull();
    }
    const error = parseChatEvent({ kind: "turnError", threadId: "t1", parentThreadId: "p1", error: "boom", createdAt: "2026-12-25T00:00:00Z" });
    expect(error && chatEventTouchesThread(error, "t1")).toBe(true);
    expect(error && chatEventTouchesThread(error, "p1")).toBe(true);
    expect(error && chatEventTouchesThread(error, "other")).toBe(false);
    const memory = parseChatEvent({ kind: "memoryChanged", applied: 1 });
    expect(memory && chatEventTouchesThread(memory, "t1")).toBe(false);
  });

  it("supports MCP server CRUD on fake transport", async () => {
    const fake = createFakeChatTransport();
    const client = createSupervisorChatClient(fake);

    const created = await client.upsertMcpServer({
      name: "linear",
      url: "https://mcp.linear.app",
      authScheme: "api_key",
      byokEnvVar: "FERRYX_MCP_LINEAR",
    });
    expect(created.ok && created.value.server.name).toBe("linear");
    const listed = await client.listMcpServers();
    expect(listed.ok && listed.value.servers).toHaveLength(1);
    const id = created.ok ? created.value.server.id : "";
    const deleted = await client.deleteMcpServer(id);
    expect(deleted).toEqual({ ok: true, value: { deleted: true, id } });
  });
});
