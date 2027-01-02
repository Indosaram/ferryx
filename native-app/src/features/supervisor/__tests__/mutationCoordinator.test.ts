import {
  InFlightActionGuard,
  OfflineMutationQueue,
  QueuedSupervisorMutation,
} from "../mutationCoordinator";
import { SUPERVISOR_OFFLINE, SupervisorResult } from "../types";
import { FakeClock } from "./testHelpers";

describe("mutationCoordinator", () => {
  test("InFlightActionGuard blocks double taps on Undo (Defect #13) and deduplicates concurrent sends", async () => {
    const guard = new InFlightActionGuard();
    let calls = 0;
    let resolveTask!: (val: string) => void;

    const first = guard.run("undo:log-1", () => {
      calls += 1;
      return new Promise<string>((resolve) => {
        resolveTask = resolve;
      });
    });

    expect(guard.isPending("undo:log-1")).toBe(true);

    const secondIgnored = await guard.run(
      "undo:log-1",
      () => {
        calls += 1;
        return Promise.resolve("second");
      },
      "ignore",
    );
    expect(secondIgnored).toEqual({ skipped: true });

    const thirdDeduped = guard.run(
      "undo:log-1",
      () => {
        calls += 1;
        return Promise.resolve("third");
      },
      "dedupe",
    );

    resolveTask("done");
    expect(await first).toEqual({ skipped: false, value: "done" });
    expect(await thirdDeduped).toEqual({ skipped: false, value: "done" });
    expect(calls).toBe(1);
    expect(guard.isPending("undo:log-1")).toBe(false);
  });

  test("OfflineMutationQueue deduplicates by idempotencyKey and coalesces pauseLane toggles", () => {
    const clock = new FakeClock(1000);
    const queue = new OfflineMutationQueue(clock);

    queue.enqueue({
      kind: "pauseLane",
      idempotencyKey: "k1",
      laneKey: "lane-a",
      paused: true,
    });
    // Exact idempotencyKey duplicate is ignored
    queue.enqueue({
      kind: "pauseLane",
      idempotencyKey: "k1",
      laneKey: "lane-a",
      paused: true,
    });
    expect(queue.size()).toBe(1);

    clock.advanceBy(500);
    // Toggle same laneKey back to false -> coalesces to single latest entry
    queue.enqueue({
      kind: "pauseLane",
      idempotencyKey: "k2",
      laneKey: "lane-a",
      paused: false,
    });

    expect(queue.size()).toBe(1);
    expect(queue.peekAll()[0]).toMatchObject({
      kind: "pauseLane",
      idempotencyKey: "k2",
      laneKey: "lane-a",
      paused: false,
      enqueuedAtMs: 1500,
    });
  });

  test("OfflineMutationQueue enqueues on OFFLINE and flushes FIFO on reconnect, dropping permanent 4xx errors", async () => {
    const clock = new FakeClock(2000);
    const queue = new OfflineMutationQueue(clock);

    const offlineErr: SupervisorResult<unknown> = {
      kind: "error",
      error: { code: SUPERVISOR_OFFLINE, message: "offline", status: null },
    };

    const r1 = await queue.sendOrEnqueue(
      { kind: "undoLogEntry", idempotencyKey: "u1", entryId: "log-1" },
      () => Promise.resolve(offlineErr),
    );
    expect(r1.status).toBe("queued");

    queue.enqueue({
      kind: "adoptArchived",
      idempotencyKey: "a1",
      goalIds: ["g1"],
    });
    queue.enqueue({
      kind: "supervisorRequest",
      idempotencyKey: "r1",
      payload: { op: "sync" },
    });

    const executed: string[] = [];
    const responses: SupervisorResult<unknown>[] = [
      { kind: "ok", value: { undone: true } },
      {
        kind: "error",
        error: { code: "FORBIDDEN", message: "view only", status: 403 },
      },
      offlineErr,
    ];

    const report = await queue.flush((m: QueuedSupervisorMutation) => {
      executed.push(m.idempotencyKey);
      return Promise.resolve(responses.shift()!);
    });

    expect(executed).toEqual(["u1", "a1", "r1"]);
    expect(report.succeeded.map((m) => m.idempotencyKey)).toEqual(["u1"]);
    expect(report.dropped.map((d) => d.mutation.idempotencyKey)).toEqual(["a1"]);
    expect(report.stoppedOffline).toBe(true);
    expect(report.remaining).toBe(1);
    expect(queue.peekAll().map((m) => m.idempotencyKey)).toEqual(["r1"]);
  });
});
