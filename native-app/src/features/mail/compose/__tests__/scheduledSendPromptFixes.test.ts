import type { DueMail } from "../../data/dueMail";
import { createScheduledSendPromptController } from "../scheduledSend";
import type { HandoffOperations, ScheduledSendTransport, SendLaterItem } from "../sendPorts";

function makeItem(id: string): SendLaterItem {
  return {
    id,
    account_id: "acct-1",
    mode: "confirm",
    status: "pending",
    scheduled_at: "2027-01-02T00:00:00Z",
    to_addresses: '["alice@example.com"]',
    subject: `Subject ${id}`,
    body_text: `Body ${id}`,
    last_error: null,
    handoff_host: null,
  } as unknown as SendLaterItem;
}

function createFakeDue(initialDue: readonly SendLaterItem[]) {
  let due: readonly SendLaterItem[] = initialDue;
  const listeners = new Set<() => void>();
  let refreshImpl: () => Promise<void> = async () => undefined;

  const dueMail = {
    get: () => ({ waiting: due, due, allowed: true }),
    subscribe(listener: () => void) {
      listeners.add(listener);
      return () => {
        listeners.delete(listener);
      };
    },
    refresh: () => refreshImpl(),
  } as unknown as DueMail;

  return {
    dueMail,
    setDue(next: readonly SendLaterItem[]) {
      due = next;
      for (const listener of [...listeners]) listener();
    },
    setRefresh(fn: () => Promise<void>) {
      refreshImpl = fn;
    },
  };
}

describe("ScheduledSendPromptController", () => {
  it("reschedules the item captured when opening the picker even if another item becomes current", async () => {
    const sched1 = makeItem("sched-1");
    const sched2 = makeItem("sched-2");
    const fakeDue = createFakeDue([sched1, sched2]);
    const rescheduleScheduledSend = jest.fn(async () => ({ changed: true }));

    const controller = createScheduledSendPromptController({
      due: fakeDue.dueMail,
      transport: {
        rescheduleScheduledSend,
      } as unknown as ScheduledSendTransport,
      handoff: {} as unknown as HandoffOperations,
    });

    controller.openPicker();
    expect(controller.get().pickerOpen).toBe(true);

    fakeDue.setDue([sched2, sched1]);
    expect(controller.get().current?.id).toBe("sched-2");

    await controller.reschedule("2027-01-03T10:00:00Z");

    expect(rescheduleScheduledSend).toHaveBeenCalledTimes(1);
    expect(rescheduleScheduledSend).toHaveBeenCalledWith("sched-1", "2027-01-03T10:00:00Z");
    expect(controller.get().pickerOpen).toBe(false);
    controller.dispose();
  });

  it("closes the picker and skips rescheduling if the captured item disappears while the picker is open", async () => {
    const sched1 = makeItem("sched-1");
    const sched2 = makeItem("sched-2");
    const fakeDue = createFakeDue([sched1, sched2]);
    const rescheduleScheduledSend = jest.fn(async () => ({ changed: true }));

    const controller = createScheduledSendPromptController({
      due: fakeDue.dueMail,
      transport: {
        rescheduleScheduledSend,
      } as unknown as ScheduledSendTransport,
      handoff: {} as unknown as HandoffOperations,
    });

    controller.openPicker();
    expect(controller.get().pickerOpen).toBe(true);

    fakeDue.setDue([sched2]);
    expect(controller.get().pickerOpen).toBe(false);
    expect(controller.get().current?.id).toBe("sched-2");

    controller.dispose();
  });

  it("keeps busy true while due.refresh is in flight and blocks duplicate sendNow calls", async () => {
    const sched1 = makeItem("sched-1");
    const fakeDue = createFakeDue([sched1]);
    let resolveRefresh: () => void = () => undefined;
    fakeDue.setRefresh(
      () =>
        new Promise<void>((resolve) => {
          resolveRefresh = resolve;
        }),
    );

    const sendScheduledNow = jest.fn(async () => ({ changed: true, status: "sending" }));
    const controller = createScheduledSendPromptController({
      due: fakeDue.dueMail,
      transport: {
        sendScheduledNow,
      } as unknown as ScheduledSendTransport,
      handoff: {} as unknown as HandoffOperations,
    });

    const firstSend = controller.sendNow();
    await Promise.resolve();
    await Promise.resolve();

    expect(controller.get().busy).toBe(true);
    await controller.sendNow();
    expect(sendScheduledNow).toHaveBeenCalledTimes(1);

    resolveRefresh();
    await firstSend;
    expect(controller.get().busy).toBe(false);
    controller.dispose();
  });

  it("clears busy and recomputes even when due.refresh rejects", async () => {
    const sched1 = makeItem("sched-1");
    const fakeDue = createFakeDue([sched1]);
    fakeDue.setRefresh(async () => {
      throw new Error("refresh failed");
    });

    const sendScheduledNow = jest.fn(async () => ({ changed: true, status: "sending" }));
    const controller = createScheduledSendPromptController({
      due: fakeDue.dueMail,
      transport: {
        sendScheduledNow,
      } as unknown as ScheduledSendTransport,
      handoff: {} as unknown as HandoffOperations,
    });

    const listener = jest.fn();
    controller.subscribe(listener);

    await expect(controller.sendNow()).resolves.toBeUndefined();
    expect(controller.get().busy).toBe(false);
    expect(listener.mock.calls.length).toBeGreaterThanOrEqual(2);
    controller.dispose();
  });
});
