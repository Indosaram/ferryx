import {
  RemoteSupervisorStore,
  buildSubscriptionKey,
  computeExpiryTimerDelayMs,
  shouldRefetchForEventFrame,
} from "../remoteSupervisorStore";
import { SUPERVISOR_CAPABILITY, SupervisorHttpResponse } from "../types";
import {
  FakeClock,
  FakeEventStream,
  FakeTransport,
  createTestApiDeps,
  createTestStoreDeps,
  flushMicrotasks,
  jsonResponse,
} from "./testHelpers";

describe("remoteSupervisorStore", () => {
  test("shouldRefetchForEventFrame honors resync boundary reasons and ignores others", () => {
    expect(shouldRefetchForEventFrame({ type: "supervisorChanged" })).toBe(true);
    expect(
      shouldRefetchForEventFrame({
        type: "inventoryInvalidated",
        reason: "subscribe",
      }),
    ).toBe(true);
    expect(
      shouldRefetchForEventFrame({
        type: "inventoryInvalidated",
        reason: "lag",
      }),
    ).toBe(true);
    expect(
      shouldRefetchForEventFrame({
        type: "inventoryInvalidated",
        reason: "restart",
      }),
    ).toBe(true);

    for (const ignored of [
      "registration",
      "filesystem",
      "concurrentCommit",
      "ownerUnavailable",
    ]) {
      expect(
        shouldRefetchForEventFrame({
          type: "inventoryInvalidated",
          reason: ignored,
        }),
      ).toBe(false);
    }
  });

  test("subscribes to /api/v1/events BEFORE initial snapshot fetch", async () => {
    const clock = new FakeClock();
    const stream = new FakeEventStream();
    const order: string[] = [];
    const transport = new FakeTransport();

    transport.enqueueHandler((path) => {
      order.push(`fetch:${path}`);
      return Promise.resolve(
        jsonResponse(200, { setupRequired: false, lanes: [], sessions: [] }),
      );
    });

    const originalSubscribe = stream.subscribe.bind(stream);
    stream.subscribe = (machineId, connId, onFrame) => {
      order.push(`subscribe:${machineId}`);
      return originalSubscribe(machineId, connId, onFrame);
    };

    const store = new RemoteSupervisorStore(
      stream,
      clock,
      createTestApiDeps(),
      createTestStoreDeps(),
    );
    store.setMachines([
      {
        machineId: "m1",
        connectionId: "c1",
        capabilities: [SUPERVISOR_CAPABILITY],
        fetch: transport.fetch,
      },
    ]);

    await flushMicrotasks();
    expect(order).toEqual(["subscribe:m1", "fetch:/api/v1/supervisor"]);
    store.dispose();
  });

  test("coalesces multiple events during an in-flight fetch into exactly one follow-up fetch", async () => {
    const clock = new FakeClock();
    const stream = new FakeEventStream();
    const transport = new FakeTransport();

    let resolveFirst!: (res: SupervisorHttpResponse) => void;
    transport.enqueueHandler(
      () =>
        new Promise((resolve) => {
          resolveFirst = resolve;
        }),
    );
    transport.enqueueResponse(
      jsonResponse(200, { setupRequired: false, lanes: [], sessions: [], version: 2 }),
    );

    const store = new RemoteSupervisorStore(
      stream,
      clock,
      createTestApiDeps(),
      createTestStoreDeps(),
    );
    store.setMachines([
      {
        machineId: "m1",
        connectionId: "c1",
        capabilities: [SUPERVISOR_CAPABILITY],
        fetch: transport.fetch,
      },
    ]);

    expect(transport.requests).toHaveLength(1);

    // Emit 3 events while first fetch is still in flight
    stream.emit("m1", { type: "supervisorChanged" });
    stream.emit("m1", { type: "inventoryInvalidated", reason: "lag" });
    stream.emit("m1", { type: "supervisorChanged" });

    // Still only 1 concurrent request
    expect(transport.requests).toHaveLength(1);

    resolveFirst(
      jsonResponse(200, { setupRequired: false, lanes: [], sessions: [], version: 1 }),
    );
    await flushMicrotasks();

    // Exactly 1 follow-up fetch ran
    expect(transport.requests).toHaveLength(2);
    expect(store.getState().settled.m1?.snapshot?.version).toBe(2);
    store.dispose();
  });

  test("retains cached snapshot across reconnect (Defect #1) and offline/error (Defect #2)", async () => {
    const clock = new FakeClock();
    const stream = new FakeEventStream();
    const transport = new FakeTransport();

    transport.enqueueResponse(
      jsonResponse(200, {
        setupRequired: false,
        lanes: [{ laneKey: "l1" }],
        sessions: [],
        version: 10,
      }),
    );

    const store = new RemoteSupervisorStore(
      stream,
      clock,
      createTestApiDeps(),
      createTestStoreDeps(),
    );
    store.setMachines([
      {
        machineId: "m1",
        connectionId: "conn-1",
        capabilities: [SUPERVISOR_CAPABILITY],
        fetch: transport.fetch,
      },
    ]);
    await flushMicrotasks();
    expect(store.getState().settled.m1?.snapshot?.version).toBe(10);

    // Reconnect with new connectionId -> stays non-null while resyncing
    let resolveReconnect!: (res: SupervisorHttpResponse) => void;
    transport.enqueueHandler(
      () =>
        new Promise((resolve) => {
          resolveReconnect = resolve;
        }),
    );
    store.setMachines([
      {
        machineId: "m1",
        connectionId: "conn-2",
        capabilities: [SUPERVISOR_CAPABILITY],
        fetch: transport.fetch,
      },
    ]);

    expect(store.getState().settled.m1?.snapshot?.version).toBe(10);
    expect(store.getState().settled.m1?.isResyncing).toBe(true);

    // Simulate offline failure on reconnect -> snapshot still retained as stale
    resolveReconnect(jsonResponse(503, {}));
    await flushMicrotasks();
    expect(store.getState().settled.m1?.state).toBe("error");
    expect(store.getState().settled.m1?.snapshot?.version).toBe(10);
    expect(store.getState().settled.m1?.isStale).toBe(true);
    store.dispose();
  });

  test("prunes removed machines from settled state (Defect #3) and preserves lanes order", async () => {
    const clock = new FakeClock();
    const stream = new FakeEventStream();
    const t1 = new FakeTransport();
    const t2 = new FakeTransport();

    t1.enqueueResponse(
      jsonResponse(200, {
        setupRequired: false,
        lanes: [{ laneKey: "a1" }, { laneKey: "a2" }],
        sessions: [],
      }),
    );
    t2.enqueueResponse(
      jsonResponse(200, {
        setupRequired: false,
        lanes: [{ laneKey: "b1" }],
        sessions: [],
      }),
    );

    const store = new RemoteSupervisorStore(
      stream,
      clock,
      createTestApiDeps(),
      createTestStoreDeps(),
    );
    store.setMachines([
      {
        machineId: "m1",
        connectionId: "c1",
        capabilities: [SUPERVISOR_CAPABILITY],
        fetch: t1.fetch,
      },
      {
        machineId: "m2",
        connectionId: "c2",
        capabilities: [SUPERVISOR_CAPABILITY],
        fetch: t2.fetch,
      },
    ]);
    await flushMicrotasks();

    expect(store.getState().lanes.map((l) => `${l.machineId}:${l.lane.laneKey}`)).toEqual([
      "m1:a1",
      "m1:a2",
      "m2:b1",
    ]);

    // Remove m1
    store.setMachines([
      {
        machineId: "m2",
        connectionId: "c2",
        capabilities: [SUPERVISOR_CAPABILITY],
        fetch: t2.fetch,
      },
    ]);

    expect(store.getState().settled.m1).toBeUndefined();
    expect(stream.activeCount("m1")).toBe(0);
    expect(stream.activeCount("m2")).toBe(1);
    store.dispose();
  });

  test("clamps supervision glow expiry timer to >= 0 (Defect #6) and picks earliest across machines", async () => {
    expect(computeExpiryTimerDelayMs(1000, 1500)).toBe(0);
    expect(computeExpiryTimerDelayMs(2000, 1500)).toBe(516);

    const clock = new FakeClock(10_000);
    const stream = new FakeEventStream();
    const t1 = new FakeTransport();
    const t2 = new FakeTransport();

    t1.enqueueResponse(
      jsonResponse(200, {
        setupRequired: false,
        lanes: [],
        sessions: [],
        glowExpiryMs: 15_000,
      }),
    );
    t2.enqueueResponse(
      jsonResponse(200, {
        setupRequired: false,
        lanes: [],
        sessions: [],
        glowExpiryMs: 12_000,
      }),
    );

    const store = new RemoteSupervisorStore(
      stream,
      clock,
      createTestApiDeps(),
      createTestStoreDeps(),
    );
    let ticks = 0;
    store.subscribe(() => {
      ticks += 1;
    });

    store.setMachines([
      {
        machineId: "m1",
        connectionId: "c1",
        capabilities: [SUPERVISOR_CAPABILITY],
        fetch: t1.fetch,
      },
      {
        machineId: "m2",
        connectionId: "c2",
        capabilities: [SUPERVISOR_CAPABILITY],
        fetch: t2.fetch,
      },
    ]);
    await flushMicrotasks();

    const beforeTicks = ticks;
    // Earliest is 12_000 -> fires at 12_016 (2_016ms from 10_000)
    clock.advanceBy(2_015);
    expect(ticks).toBe(beforeTicks);
    clock.advanceBy(1);
    expect(ticks).toBe(beforeTicks + 1);
    expect(store.getState().nowMs).toBe(12_016);
    store.dispose();
  });

  test("buildSubscriptionKey encodes machineId, connectionId, and capability presence", () => {
    const key = buildSubscriptionKey([
      {
        machineId: "m1",
        connectionId: null,
        capabilities: null,
        fetch: new FakeTransport().fetch,
      },
      {
        machineId: "m2",
        connectionId: "c2",
        capabilities: [SUPERVISOR_CAPABILITY],
        fetch: new FakeTransport().fetch,
      },
    ]);
    expect(key).toBe("m1\u0000\u0000?\u0001m2\u0000c2\u0000true");
  });
});
