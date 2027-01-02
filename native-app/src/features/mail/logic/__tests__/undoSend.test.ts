import type { UndoSendApi } from "../ports";
import {
  computeUndoToastBottomPx,
  createUndoSendService,
  createUndoSendToast,
  undoSendRequest,
} from "../undoSend";
import { createFakeClock } from "./fakeClock";

describe("undoSendService", () => {
  test("clamps delay to >= 1 second and deduplicates idempotent sends", async () => {
    const clock = createFakeClock(Date.UTC(2027, 0, 2, 12, 0, 0));
    let scheduleCalls = 0;

    const api: UndoSendApi = {
      async scheduleSend(req) {
        scheduleCalls += 1;
        return { id: "sched-1", scheduled_at: req.scheduled_at, status: "pending" };
      },
      async cancelScheduledSend() {
        return { cancelled: true };
      },
      async listScheduledSends() {
        return [];
      },
    };

    const req = undoSendRequest({ to: ["a@b.com"], subject: "Hi", body: "Hello" }, 0, clock.now());
    expect(req.scheduled_at).toBe("2027-01-02T12:00:01.000Z");

    const service = createUndoSendService(api, clock);
    const [id1, id2] = await Promise.all([
      service.queueDelayedSend("key-1", { to: ["a@b.com"], subject: "Hi", body: "Hello" }, 5),
      service.queueDelayedSend("key-1", { to: ["a@b.com"], subject: "Hi", body: "Hello" }, 5),
    ]);

    expect(id1).toBe("sched-1");
    expect(id2).toBe("sched-1");
    expect(scheduleCalls).toBe(1);
  });

  test("returns uncertain (not false cancelled) when legacy backend omits row or list fails", async () => {
    const clock = createFakeClock(1000);

    const apiMissing: UndoSendApi = {
      scheduleSend: async () => ({ id: "s1", scheduled_at: "2027-01-02T12:00:05.000Z", status: "pending" }),
      cancelScheduledSend: async () => ({}),
      listScheduledSends: async () => [],
    };
    const svcMissing = createUndoSendService(apiMissing, clock);
    expect(await svcMissing.undoQueuedSend("s1")).toBe("uncertain");

    const apiFailing: UndoSendApi = {
      scheduleSend: async () => ({ id: "s2", scheduled_at: "2027-01-02T12:00:05.000Z", status: "pending" }),
      cancelScheduledSend: async () => ({}),
      listScheduledSends: async () => {
        throw new Error("network");
      },
    };
    const svcFailing = createUndoSendService(apiFailing, clock);
    expect(await svcFailing.undoQueuedSend("s2")).toBe("uncertain");

    const apiSent: UndoSendApi = {
      scheduleSend: async () => ({ id: "s3", scheduled_at: "2027-01-02T12:00:05.000Z", status: "pending" }),
      cancelScheduledSend: async () => ({}),
      listScheduledSends: async () => [
        { id: "s3", scheduled_at: "2027-01-02T12:00:05.000Z", status: "sent" },
      ],
    };
    const svcSent = createUndoSendService(apiSent, clock);
    expect(await svcSent.undoQueuedSend("s3")).toBe("tooLate");
  });
});

describe("undoSendToast", () => {
  test("counts down from deadline without drift, fires onComplete once, and computes stack offset", () => {
    expect(computeUndoToastBottomPx(0)).toBe(24);
    expect(computeUndoToastBottomPx(2)).toBe(144);

    const clock = createFakeClock(10_000);
    let undoCalls = 0;
    let completeCalls = 0;

    const toast = createUndoSendToast({
      delaySeconds: 5,
      clock,
      onUndo: () => {
        undoCalls += 1;
      },
      onComplete: () => {
        completeCalls += 1;
      },
    });

    expect(toast.getState().remainingSeconds).toBe(5);
    expect(toast.getState().visible).toBe(true);

    // Simulate background jump of 5 seconds at once.
    clock.advanceBy(5_000);
    expect(toast.getState().remainingSeconds).toBe(0);
    expect(toast.getState().visible).toBe(false);
    expect(completeCalls).toBe(1);
    expect(undoCalls).toBe(0);
  });

  test("guards double-tap on undo and resyncs when delaySeconds changes", () => {
    const clock = createFakeClock(10_000);
    let undoCalls = 0;
    let completeCalls = 0;

    const toast = createUndoSendToast({
      delaySeconds: 3,
      clock,
      onUndo: () => {
        undoCalls += 1;
      },
      onComplete: () => {
        completeCalls += 1;
      },
    });

    clock.advanceBy(1_000);
    expect(toast.getState().remainingSeconds).toBe(2);

    toast.updateDelay(10);
    expect(toast.getState().remainingSeconds).toBe(10);

    expect(toast.undo()).toBe(true);
    expect(toast.undo()).toBe(false);
    expect(undoCalls).toBe(1);
    expect(toast.getState().visible).toBe(false);

    clock.advanceBy(15_000);
    expect(completeCalls).toBe(0);
  });
});
