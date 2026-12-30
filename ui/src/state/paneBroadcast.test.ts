import { act, renderHook } from "@testing-library/react";
import { afterEach, describe, expect, it, onTestFinished, vi } from "vitest";

const core = vi.hoisted(() => ({ invoke: vi.fn(async (_command: string, _args?: unknown): Promise<unknown> => undefined) }));
vi.mock("@tauri-apps/api/core", () => core);

import { NativeTerminalInputQueueManager, terminalInputQueue } from "../lib/nativeTerminalInputQueue";
import {
  BROADCAST_OPERATION_NAME,
  broadcastInputToLeaves,
  createPaneBroadcastStore,
  isBroadcastActive,
  retryFailedBroadcast,
  usePaneBroadcastSelection,
  type AgentControlDispatchOutcome,
  type BroadcastEnqueue,
  type ResolvedBroadcastTarget,
} from "./paneBroadcast";

function target(leafId: string, backendSessionId: string, extra: Partial<ResolvedBroadcastTarget> = {}): ResolvedBroadcastTarget {
  return { leafId, backendSessionId, isAgentControlled: false, draftHeld: false, generation: null, ...extra };
}

function resolverFor(targets: ResolvedBroadcastTarget[]) {
  const byLeaf = new Map(targets.map((entry) => [entry.leafId, entry]));
  return (leafId: string) => byLeaf.get(leafId) ?? null;
}

function queueEnqueue(queue: NativeTerminalInputQueueManager): BroadcastEnqueue {
  return (sessionId, generation, payloadBytes, operation, customRequestId, operationName) =>
    queue.enqueue(sessionId, generation, payloadBytes, operation, customRequestId, operationName);
}

afterEach(() => {
  terminalInputQueue.resetForTest();
  core.invoke.mockClear();
});

describe("broadcast selection store", () => {
  it("toggles, adds, removes and clears, notifying only on real changes", () => {
    const store = createPaneBroadcastStore();
    const listener = vi.fn();
    onTestFinished(store.subscribe(listener));

    store.toggle("a");
    store.add(["b", "c", "a"]);
    expect([...store.getSnapshot().selectedLeafIds]).toEqual(["a", "b", "c"]);
    expect(isBroadcastActive(store.getSnapshot().selectedLeafIds)).toBe(true);

    store.toggle("a");
    store.remove("b");
    store.remove("missing");
    store.add(["c"]);
    expect([...store.getSnapshot().selectedLeafIds]).toEqual(["c"]);
    expect(isBroadcastActive(store.getSnapshot().selectedLeafIds)).toBe(false);

    store.clear();
    store.clear();
    expect(store.getSnapshot().selectedLeafIds.size).toBe(0);
    expect(listener).toHaveBeenCalledTimes(5);
  });

  it("feeds useSyncExternalStore readers", () => {
    const store = createPaneBroadcastStore();
    const { result } = renderHook(() => usePaneBroadcastSelection(store));
    expect(result.current.size).toBe(0);
    act(() => store.add(["left", "right"]));
    expect([...result.current]).toEqual(["left", "right"]);
    act(() => store.clear());
    expect(result.current.size).toBe(0);
  });
});

describe("broadcastInputToLeaves", () => {
  it("does not send the end of a line whose beginning a pane lost, and sends the next one", async () => {
    terminalInputQueue.markInputLost("s-lost");
    const args = { selectedLeafIds: ["a"], resolveTarget: resolverFor([target("a", "s-lost")]), payload: { text: "tail\r" } };

    const receipt = await broadcastInputToLeaves(args);
    expect(core.invoke).not.toHaveBeenCalled();
    expect(receipt.retryableLeafIds).toEqual(["a"]);

    expect((await broadcastInputToLeaves(args)).counts.sent).toBe(1);
  });

  it("writes once per backendSessionId and records the mirror as deduplicated", async () => {
    const queue = new NativeTerminalInputQueueManager();
    const enqueue = vi.fn(queueEnqueue(queue));
    const writeInput = vi.fn(async () => undefined);

    const receipt = await broadcastInputToLeaves({
      selectedLeafIds: ["leaf-1", "leaf-1-mirror", "leaf-2"],
      resolveTarget: resolverFor([target("leaf-1", "s-a"), target("leaf-1-mirror", "s-a"), target("leaf-2", "s-b")]),
      payload: { text: "ls\r" },
      enqueue,
      writeInput,
    });

    expect(enqueue).toHaveBeenCalledTimes(2);
    expect(enqueue.mock.calls.map((call) => call[0])).toEqual(["s-a", "s-b"]);
    expect(enqueue.mock.calls.every((call) => call[2] === 3 && call[5] === BROADCAST_OPERATION_NAME)).toBe(true);
    expect(writeInput).toHaveBeenCalledTimes(2);
    expect(receipt.uniqueSessionCount).toBe(2);
    expect(receipt.targets).toEqual([
      { leafId: "leaf-1", backendSessionId: "s-a", route: "terminal", status: "sent" },
      { leafId: "leaf-1-mirror", backendSessionId: "s-a", route: "terminal", status: "deduplicated", primaryLeafId: "leaf-1" },
      { leafId: "leaf-2", backendSessionId: "s-b", route: "terminal", status: "sent" },
    ]);
    expect(receipt.counts).toEqual({ sent: 2, queued: 0, failed: 0, unknown: 0, deduplicated: 1 });
    expect(receipt.retryableLeafIds).toEqual([]);
  });

  it("isolates a full queue on one pane from its siblings and offers only it for retry", async () => {
    const queue = new NativeTerminalInputQueueManager({ maxQueueEntries: 1 });
    let releaseBlocker!: () => void;
    const blocker = queue.enqueue("s-b", null, 1, () => new Promise<void>((resolve) => { releaseBlocker = resolve; }));
    onTestFinished(async () => {
      releaseBlocker();
      await blocker;
    });
    const writeInput = vi.fn(async (resolved: ResolvedBroadcastTarget) => {
      if (resolved.backendSessionId === "s-c") throw new Error("pty write timed out");
    });

    const receipt = await broadcastInputToLeaves({
      selectedLeafIds: new Set(["a", "b", "c"]),
      resolveTarget: resolverFor([target("a", "s-a"), target("b", "s-b"), target("c", "s-c")]),
      payload: { text: "y" },
      enqueue: queueEnqueue(queue),
      writeInput,
    });

    expect(receipt.targets).toEqual([
      { leafId: "a", backendSessionId: "s-a", route: "terminal", status: "sent" },
      { leafId: "b", backendSessionId: "s-b", route: "terminal", status: "failed", reason: "QUEUE_FULL", preWrite: true },
      { leafId: "c", backendSessionId: "s-c", route: "terminal", status: "unknown", reason: "WRITE_OUTCOME_UNKNOWN" },
    ]);
    expect(receipt.counts).toEqual({ sent: 1, queued: 0, failed: 1, unknown: 1, deduplicated: 0 });
    expect(receipt.retryableLeafIds).toEqual(["b"]);
  });

  it("routes agent-controlled panes through dispatchAgentControl and never through the terminal queue", async () => {
    const enqueue = vi.fn<BroadcastEnqueue>(async (_session, _generation, _bytes, operation) => {
      await operation("req-1");
    });
    const dispatchAgentControl = vi.fn(
      async (resolved: ResolvedBroadcastTarget): Promise<AgentControlDispatchOutcome> =>
        resolved.draftHeld ? { status: "queued", reason: "HUMAN_DRAFT" } : { status: "sent" },
    );

    const receipt = await broadcastInputToLeaves({
      selectedLeafIds: ["agent-draft", "agent-idle", "shell"],
      resolveTarget: resolverFor([
        target("agent-draft", "s-agent-1", { isAgentControlled: true, draftHeld: true }),
        target("agent-idle", "s-agent-2", { isAgentControlled: true }),
        target("shell", "s-shell"),
      ]),
      payload: { text: "continue" },
      enqueue,
      dispatchAgentControl,
      writeInput: async () => undefined,
    });

    expect(dispatchAgentControl).toHaveBeenCalledTimes(2);
    expect(dispatchAgentControl.mock.calls[0][0]).toMatchObject({ leafId: "agent-draft", draftHeld: true });
    expect(enqueue).toHaveBeenCalledTimes(1);
    expect(enqueue.mock.calls[0][0]).toBe("s-shell");
    expect(receipt.targets.map((entry) => [entry.leafId, entry.route, entry.status])).toEqual([
      ["agent-draft", "agent", "queued"],
      ["agent-idle", "agent", "sent"],
      ["shell", "terminal", "sent"],
    ]);
    expect(receipt.retryableLeafIds).toEqual([]);
  });

  it("never retries unknown agent outcomes and fails agent panes before writing without a dispatcher", async () => {
    const unknownReceipt = await broadcastInputToLeaves({
      selectedLeafIds: ["held", "rejected"],
      resolveTarget: resolverFor([
        target("held", "s-1", { isAgentControlled: true }),
        target("rejected", "s-2", { isAgentControlled: true }),
      ]),
      payload: { text: "go" },
      dispatchAgentControl: async (resolved) => {
        if (resolved.leafId === "rejected") throw new Error("daemon went away");
        return { status: "unknown", reason: "held" };
      },
    });
    expect(unknownReceipt.targets.map((entry) => entry.status)).toEqual(["unknown", "unknown"]);
    expect(unknownReceipt.retryableLeafIds).toEqual([]);

    const noDispatcher = await broadcastInputToLeaves({
      selectedLeafIds: ["agent"],
      resolveTarget: resolverFor([target("agent", "s-1", { isAgentControlled: true })]),
      payload: { text: "go" },
      enqueue: vi.fn<BroadcastEnqueue>(),
    });
    expect(noDispatcher.targets).toEqual([
      { leafId: "agent", backendSessionId: "s-1", route: "agent", status: "failed", reason: "AGENT_CONTROL_UNAVAILABLE", preWrite: true },
    ]);
    expect(noDispatcher.retryableLeafIds).toEqual(["agent"]);
  });

  it("does not type over a held draft in a terminal pane and reports unresolved leaves", async () => {
    const enqueue = vi.fn<BroadcastEnqueue>();
    const receipt = await broadcastInputToLeaves({
      selectedLeafIds: ["drafting", "gone"],
      resolveTarget: (leafId) => (leafId === "drafting" ? target("drafting", "s-1", { draftHeld: true }) : null),
      payload: { text: "x" },
      enqueue,
    });
    expect(enqueue).not.toHaveBeenCalled();
    expect(receipt.targets).toEqual([
      { leafId: "drafting", backendSessionId: "s-1", route: "terminal", status: "failed", reason: "HUMAN_DRAFT_HELD", preWrite: true },
      { leafId: "gone", backendSessionId: null, route: null, status: "failed", reason: "TARGET_UNRESOLVED", preWrite: true },
    ]);
    expect(receipt.uniqueSessionCount).toBe(1);
  });

  it("retries only the pre-write failures of a receipt", async () => {
    const queue = new NativeTerminalInputQueueManager({ maxQueueEntries: 1 });
    let releaseBlocker!: () => void;
    const blocker = queue.enqueue("s-b", null, 1, () => new Promise<void>((resolve) => { releaseBlocker = resolve; }));
    const writes: string[] = [];
    const args = {
      resolveTarget: resolverFor([target("a", "s-a"), target("b", "s-b"), target("c", "s-c")]),
      payload: { text: "z" },
      enqueue: queueEnqueue(queue),
      writeInput: async (resolved: ResolvedBroadcastTarget) => {
        writes.push(resolved.backendSessionId);
        if (resolved.backendSessionId === "s-c") throw new Error("lost ack");
      },
    };

    const first = await broadcastInputToLeaves({ ...args, selectedLeafIds: ["a", "b", "c"] });
    expect(first.retryableLeafIds).toEqual(["b"]);

    releaseBlocker();
    await blocker;
    writes.length = 0;
    const retried = await retryFailedBroadcast(first, args);
    expect(writes).toEqual(["s-b"]);
    expect(retried.targets).toEqual([{ leafId: "b", backendSessionId: "s-b", route: "terminal", status: "sent" }]);
  });

  it("uses the singleton terminalInputQueue and cmd_native_terminal_send_input by default", async () => {
    const enqueueSpy = vi.spyOn(terminalInputQueue, "enqueue");
    onTestFinished(() => enqueueSpy.mockRestore());

    const receipt = await broadcastInputToLeaves({
      selectedLeafIds: ["p1", "p1-copy"],
      resolveTarget: resolverFor([target("p1", "s-x", { generation: 4 }), target("p1-copy", "s-x", { generation: 4 })]),
      payload: { text: "pwd\r" },
    });

    expect(enqueueSpy).toHaveBeenCalledTimes(1);
    const sends = core.invoke.mock.calls.filter(([command]) => command === "cmd_native_terminal_send_input");
    expect(sends).toHaveLength(1);
    expect(sends[0][1]).toEqual(expect.objectContaining({ sessionId: "s-x", input: { text: "pwd\r" }, generation: 4 }));
    expect(receipt.counts.sent).toBe(1);
    expect(receipt.counts.deduplicated).toBe(1);
  });
});
