import { MailError } from "../../data/errors";
import { IdempotentExecutor, OfflineMutationQueue, withTimeout } from "../runtime";
import { createDeferred, createFakeClock, createFakeConnectivity, flushMicrotasks } from "./testDoubles";

describe("runtime primitives", () => {
  test("withTimeout rejects with MailError when injected clock expires and clears timer on success", async () => {
    const clock = createFakeClock();
    const pending = createDeferred<string>();

    const timedOut = withTimeout(clock, 500, () => pending.promise, "MAIL_TIMEOUT");
    expect(clock.pendingCount()).toBe(1);

    clock.advance(500);
    await expect(timedOut).rejects.toMatchObject({ code: "MAIL_TIMEOUT" });
    expect(clock.pendingCount()).toBe(0);

    const fast = await withTimeout(clock, 500, () => Promise.resolve("ok"));
    expect(fast).toBe("ok");
    expect(clock.pendingCount()).toBe(0);
  });

  test("IdempotentExecutor blocks double-tap concurrent calls on the same lock key", async () => {
    const clock = createFakeClock();
    const executor = new IdempotentExecutor(clock, "test");
    const gate = createDeferred<number>();

    const first = executor.runExclusive("save", () => gate.promise);
    const second = await executor.runExclusive("save", () => Promise.resolve(99));

    expect(second).toEqual({ skipped: true });
    expect(executor.isBusy("save")).toBe(true);

    gate.resolve(42);
    await expect(first).resolves.toEqual({ skipped: false, value: 42 });
    expect(executor.isBusy("save")).toBe(false);
  });

  test("OfflineMutationQueue coalesces by dedupeKey while offline and flushes FIFO on reconnect", async () => {
    const clock = createFakeClock();
    const connectivity = createFakeConnectivity(false);
    const sent: { payload: string; key: string }[] = [];

    const queue = new OfflineMutationQueue<string>({
      clock,
      connectivity,
      send: async (payload, key) => {
        sent.push({ payload, key });
      },
    });

    await queue.enqueue("color:red", "k1", "color:a1");
    await queue.enqueue("color:blue", "k2", "color:a1"); // coalesces
    await queue.enqueue("order:1,2", "k3", "order");

    expect(queue.size()).toBe(2);
    expect(sent).toEqual([]);

    connectivity.setOnline(true);
    await flushMicrotasks();

    expect(queue.size()).toBe(0);
    expect(sent).toEqual([
      { payload: "color:blue", key: "k2" },
      { payload: "order:1,2", key: "k3" },
    ]);

    queue.dispose();
  });

  test("OfflineMutationQueue preserves idempotencyKey on transient retry and reports permanent failure", async () => {
    const clock = createFakeClock();
    const connectivity = createFakeConnectivity(true);
    const attempts: string[] = [];
    const permanentFailures: string[] = [];

    let shouldFailTransient = true;
    const queue = new OfflineMutationQueue<string>({
      clock,
      connectivity,
      maxAttempts: 2,
      send: async (payload, key) => {
        attempts.push(`${payload}:${key}`);
        if (payload === "transient" && shouldFailTransient) {
          throw new MailError("MAIL_UNAVAILABLE", "offline");
        }
        if (payload === "bad") {
          throw new MailError("INVALID_ARGUMENT", "rejected");
        }
      },
      onPermanentFailure: (item) => permanentFailures.push(item.payload),
    });

    const transientOutcome = await queue.enqueue("transient", "key-t1");
    expect(transientOutcome).toEqual({ status: "queued", idempotencyKey: "key-t1" });

    shouldFailTransient = false;
    await queue.flush();
    expect(attempts).toEqual(["transient:key-t1", "transient:key-t1"]);
    expect(queue.size()).toBe(0);

    const badOutcome = await queue.enqueue("bad", "key-b1");
    expect(badOutcome.status).toBe("failed");
    expect(permanentFailures).toEqual([]);

    queue.dispose();
  });
});
