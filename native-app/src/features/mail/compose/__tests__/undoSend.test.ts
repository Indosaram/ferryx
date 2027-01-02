import { MailError } from "../../data/errors";
import type { SendTransport } from "../sendPorts";
import { createIdempotentSendQueue, createUndoSendController } from "../undoSend";
import { createDeferred, createFakeClock, createFakeNetwork, flushMicrotasks } from "./testHelpers";

describe("createUndoSendController", () => {
  it("uses wall-clock deadline so mobile backgrounding does not drift (Contract §8 fix)", () => {
    const clock = createFakeClock(10_000);
    const onUndo = jest.fn();
    const onComplete = jest.fn();
    const ctrl = createUndoSendController(clock, { onUndo, onComplete });

    ctrl.start(10);
    expect(ctrl.get()).toMatchObject({ phase: "counting", remainingSeconds: 10, visible: true });

    // Simulate app backgrounded for 6.2s without intermediate timer ticks.
    clock.setNow(16_200);
    ctrl.sync();
    expect(ctrl.get().remainingSeconds).toBe(4);
    expect(onComplete).not.toHaveBeenCalled();

    // Advance past deadline.
    clock.advance(4_000);
    expect(ctrl.get()).toMatchObject({ phase: "completed", remainingSeconds: 0, visible: false });
    expect(onComplete).toHaveBeenCalledTimes(1);
    expect(onUndo).not.toHaveBeenCalled();
  });

  it("is idempotent on double-tap Undo and never fires onComplete after Undo (Contract §8 fix)", () => {
    const clock = createFakeClock(10_000);
    const onUndo = jest.fn();
    const onComplete = jest.fn();
    const ctrl = createUndoSendController(clock, { onUndo, onComplete });

    ctrl.start(5);
    expect(ctrl.undo()).toBe(true);
    expect(ctrl.undo()).toBe(false);
    clock.advance(10_000);

    expect(onUndo).toHaveBeenCalledTimes(1);
    expect(onComplete).not.toHaveBeenCalled();
    expect(ctrl.get().phase).toBe("cancelled");
  });

  it("handles delaySeconds <= 0 immediately without division by zero (Contract §8 fix)", () => {
    const clock = createFakeClock(10_000);
    const onUndo = jest.fn();
    const onComplete = jest.fn();
    const ctrl = createUndoSendController(clock, { onUndo, onComplete });

    ctrl.start(0);
    expect(ctrl.get()).toMatchObject({ phase: "completed", progress: 0, visible: false });
    expect(onComplete).toHaveBeenCalledTimes(1);
    expect(ctrl.undo()).toBe(false);
  });
});

describe("createIdempotentSendQueue", () => {
  it("deduplicates by idempotencyKey, queues offline, and flushes in FIFO order on reconnect", async () => {
    const clock = createFakeClock(1_000);
    const network = createFakeNetwork(false);
    const sent: string[] = [];
    const transport: SendTransport<{ subject: string }> = {
      async send(key, payload) {
        sent.push(`${key}:${payload.subject}`);
      },
    };
    const queue = createIdempotentSendQueue({ transport, clock, network });

    expect(queue.enqueue("k1", { subject: "First" })).toBe(true);
    expect(queue.enqueue("k1", { subject: "Duplicate" })).toBe(false);
    expect(queue.enqueue("k2", { subject: "Second" })).toBe(true);
    expect(sent).toEqual([]);

    // Cancel k2 before reconnect.
    expect(queue.cancel("k2")).toBe(true);
    expect(queue.enqueue("k3", { subject: "Third" })).toBe(true);

    network.setOnline(true);
    await flushMicrotasks();

    expect(sent).toEqual(["k1:First", "k3:Third"]);
    expect(queue.get().items.every((i) => i.status === "sent")).toBe(true);
  });

  it("keeps transient errors queued and marks permanent errors failed until retried", async () => {
    const clock = createFakeClock(1_000);
    const network = createFakeNetwork(true);
    let callCount = 0;
    const gate = createDeferred<void>();
    const transport: SendTransport<string> = {
      async send(key) {
        callCount += 1;
        if (key === "perm" && callCount === 1) {
          throw new MailError("MAIL_AUTH_REQUIRED", "Sign in again");
        }
        if (key === "temp" && callCount === 2) {
          throw new MailError("MAIL_UNAVAILABLE", "Temporary outage");
        }
        await gate.promise;
      },
    };
    const queue = createIdempotentSendQueue({ transport, clock, network });

    queue.enqueue("perm", "a");
    queue.enqueue("temp", "b");
    await flushMicrotasks();

    expect(queue.get().items).toMatchObject([
      { idempotencyKey: "perm", status: "failed", lastErrorCode: "MAIL_AUTH_REQUIRED" },
      { idempotencyKey: "temp", status: "queued", lastErrorCode: "MAIL_UNAVAILABLE" },
    ]);

    gate.resolve();
    expect(queue.retry("perm")).toBe(true);
    await flushMicrotasks();

    expect(queue.get().items.every((i) => i.status === "sent")).toBe(true);
  });
});
